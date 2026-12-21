//! `cidr release chain <mode> <commit>`: the host-side driver of the release chain's units.
//!
//! A release that goes to registries is three host units (fetch, build, publish) plus root steps around them and a failure
//! handler. This command is what those units run: it reads the request of one commit (`$RC_REQUESTS/<commit>`: `REPO=` and
//! `TAG=` lines a job wrote, so nothing in it is trusted), checks the shapes and the owner's permit, seals or reuses a
//! finished result, and otherwise runs exactly one cidr command with the arguments of the unit's role — the fetch takes
//! `--forge`, `--signer` and `--signature`; the build takes `--source` and `--fetch-owner` and no forge at all; the publish
//! takes the permit, the state, the spool and its owner, the journal and the identity, and the dry unit adds `--dry-run`.
//! It decides nothing about the release: every gate is cidr's own, made again by each unit's command.
//!
//! With `$RC_CIDR` set, that program is spawned with those arguments and its exit code is propagated. Without it, the same
//! commands run in-process (`fetch::run`, `build::run`, `publish::run`), including publish's deferred code 75.
//!
//! The environment is the unit's declaration (`hosts/srv/release-chain.nix` in the infrastructure tree):
//! `RC_REQUESTS`, `RC_PERMIT`, `RC_FORGE`, `RC_SIGNER`, `RC_SIGNATURE` always; `RC_SOURCE` and `RC_SOURCE_OWNER` for the
//! fetch and build units; `RC_SPOOL` and `RC_SPOOL_OWNER` for the build and publish units; `RC_GROUP` and `RC_SEAL_UID`
//! (default 0) for the root steps; `RC_STATE` for the publish unit; the journal variables when `RC_JOURNAL_REPO` is set;
//! `RC_AUR_KNOWN_HOSTS` when set; `CREDENTIALS_DIRECTORY`, `MONITOR_UNIT`, `MONITOR_SERVICE_RESULT` and `RC_LOGS` for the
//! failure handler. No variable carries a secret.
use super::permit::Permit;
use super::secret::{Credentials, FORGE_WRITE};
use cidf::http::{Http, Method, Request};
use cidf::RepoId;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

/// A refusal of the chain: printed as `release-chain: REFUSED: <message>`, exit code 2, before anything is started.
#[derive(Debug)]
struct Refused(String);

type ChainResult<T> = Result<T, Refused>;

fn refuse(message: impl Into<String>) -> Refused {
    Refused(message.into())
}

const MODES: [&str; 9] = [
    "source",
    "spool",
    "publish",
    "dry",
    "prepare-source",
    "prepare-spool",
    "seal-source",
    "seal-spool",
    "failed",
];

/// Exactly 40 lowercase hex characters.
fn valid_commit(commit: &str) -> bool {
    commit.len() == 40
        && commit
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// `owner/name` of plain components, and a repo id: `..` or an extra slash is no repository of this shape.
fn valid_repo(repo: &str) -> bool {
    let plain = |part: &str| {
        !part.is_empty()
            && part
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
    };
    match repo.split_once('/') {
        Some((owner, name)) => plain(owner) && plain(name) && RepoId::parse(repo).is_ok(),
        None => false,
    }
}

/// `v<major>.<minor>.<patch>` with an optional `-<pre>` of `[0-9A-Za-z.-]`.
fn is_version_tag(tag: &str) -> bool {
    let Some(rest) = tag.strip_prefix('v') else {
        return false;
    };
    fn digits(s: &str) -> Option<&str> {
        let end = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
        (!s[..end].is_empty()).then_some(&s[end..])
    }
    let Some(rest) = digits(rest) else {
        return false;
    };
    let Some(rest) = rest.strip_prefix('.') else {
        return false;
    };
    let Some(rest) = digits(rest) else {
        return false;
    };
    let Some(rest) = rest.strip_prefix('.') else {
        return false;
    };
    let Some(rest) = digits(rest) else {
        return false;
    };
    rest.is_empty()
        || rest.strip_prefix('-').is_some_and(|pre| {
            !pre.is_empty()
                && pre
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b".-".contains(&b))
        })
}

/// A code release tag: `vX.Y.Z[-pre]` for one program, `<product>-vX.Y.Z[-pre]` for several (a product is lowercase
/// letters and digits, starting with a letter — the first `-` separates it, and what follows must be the version tag).
fn valid_tag(tag: &str) -> bool {
    if is_version_tag(tag) {
        return true;
    }
    match tag.split_once('-') {
        Some((product, rest)) => {
            product
                .bytes()
                .next()
                .is_some_and(|b| b.is_ascii_lowercase())
                && product
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
                && is_version_tag(rest)
        }
        None => false,
    }
}

/// The first `KEY=value` line of the request (a file with two `REPO` lines is read by its first).
fn field(text: &str, key: &str) -> Option<String> {
    let prefix = format!("{key}=");
    text.lines()
        .find_map(|line| line.strip_prefix(&prefix))
        .map(|value| value.trim_end_matches('\r').to_owned())
}

/// A chain unit's name, strictly: the only names that may be used as a log file name.
fn valid_chain_unit(unit: &str) -> bool {
    for prefix in ["cidrsource", "cidrspool", "cidrpublishdry", "cidrpublish"] {
        if let Some(rest) = unit.strip_prefix(prefix).and_then(|r| r.strip_prefix('@')) {
            return rest.strip_suffix(".service").is_some_and(valid_commit);
        }
    }
    false
}

/// One line, printable ASCII only, runs of spaces collapsed, trimmed, at most `n` characters.
fn printable_one_line(text: &str, n: usize) -> String {
    let replaced: String = text
        .chars()
        .map(|c| if (' '..='~').contains(&c) { c } else { ' ' })
        .collect();
    replaced
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(n)
        .collect()
}

/// The last refusal of this run in the failed unit's log: scan backwards from the end until a line starting with `Error: `
/// or `release-chain: REFUSED: `, but stop at this run's own start line (`release-chain: <step> repository ...`) so an
/// older run's refusal, a passed gate's progress line, or later noise is never posted.
fn reason_from_log(text: &str) -> String {
    for line in text.lines().rev() {
        if line.starts_with("release-chain: source repository ")
            || line.starts_with("release-chain: spool repository ")
            || line.starts_with("release-chain: publish repository ")
            || line.starts_with("release-chain: dry repository ")
        {
            break;
        }
        if let Some(reason) = line
            .strip_prefix("Error: ")
            .or_else(|| line.strip_prefix("release-chain: REFUSED: "))
        {
            return printable_one_line(reason, 100);
        }
    }
    String::new()
}

/// The numeric gid for `spec`: a number, or a group name read from `/etc/group` (as `spool::resolve_owner` reads `/etc/passwd`).
fn resolve_group(spec: &str) -> ChainResult<u32> {
    if let Ok(gid) = spec.parse::<u32>() {
        return Ok(gid);
    }
    let group = std::fs::read_to_string("/etc/group").map_err(|e| {
        refuse(format!(
            "cannot read /etc/group to find the group {spec:?}: {e}"
        ))
    })?;
    group_from_group(&group, spec)
        .ok_or_else(|| refuse(format!("the chain's group {spec:?} is not in /etc/group")))
}

fn group_from_group(group: &str, name: &str) -> Option<u32> {
    group.lines().find_map(|line| {
        let mut fields = line.split(':');
        (fields.next()? == name).then(|| fields.nth(1)?.parse().ok())?
    })
}

/// The seal owner's uid: `$RC_SEAL_UID`, default 0; `None` when set but not a uid (then nothing is sealed).
fn seal_uid(get: &dyn Fn(&str) -> Option<String>) -> Option<u32> {
    match get("RC_SEAL_UID") {
        None => Some(0),
        Some(value) if value.is_empty() => Some(0),
        Some(value) => value.parse().ok(),
    }
}

fn need(get: &dyn Fn(&str) -> Option<String>, name: &str) -> ChainResult<String> {
    match get(name) {
        Some(value) if !value.is_empty() => Ok(value),
        _ => Err(refuse(format!("{name} is not set (the unit declares it)"))),
    }
}

fn opt(get: &dyn Fn(&str) -> Option<String>, name: &str) -> String {
    get(name)
        .filter(|value| !value.is_empty())
        .unwrap_or_default()
}

/// The instance directory of one kind: `<dir>/<commit>`.
fn instance_dir(
    get: &dyn Fn(&str) -> Option<String>,
    kind: &str,
    commit: &str,
) -> ChainResult<PathBuf> {
    let base = match kind {
        "source" => need(get, "RC_SOURCE")?,
        _ => need(get, "RC_SPOOL")?,
    };
    Ok(PathBuf::from(base).join(commit))
}

fn manifest_of(kind: &str) -> &'static str {
    match kind {
        "source" => "source.json",
        _ => "packages.json",
    }
}

#[cfg(unix)]
fn owned_file(path: &Path, uid: u32) -> bool {
    use std::os::unix::fs::MetadataExt;
    std::fs::symlink_metadata(path)
        .is_ok_and(|meta| meta.is_file() && !meta.file_type().is_symlink() && meta.uid() == uid)
}

/// A sealed result of exactly this repository, tag and commit: the marker and the manifest belong to the seal's owner, the
/// manifest names the same repository, tag and commit as the request, and every file the manifest names is still there as a
/// plain file of the seal's owner with one link and the digest the manifest holds. Anything else is "not sealed".
#[cfg(unix)]
fn is_sealed(
    dir: &Path,
    manifest_name: &str,
    repo: &str,
    tag: &str,
    commit: &str,
    seal: Option<u32>,
) -> bool {
    use std::os::unix::fs::MetadataExt;
    let Some(seal_uid) = seal else { return false };
    let meta = std::fs::symlink_metadata(dir);
    if !meta.is_ok_and(|m| m.is_dir() && !m.file_type().is_symlink()) {
        return false;
    }
    if !owned_file(&dir.join("SEALED"), seal_uid) {
        return false;
    }
    let out = dir.join("out");
    let manifest_path = out.join(manifest_name);
    if !owned_file(&manifest_path, seal_uid) {
        return false;
    }
    let Ok(bytes) = std::fs::read(&manifest_path) else {
        return false;
    };
    let Ok(manifest) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
        return false;
    };
    let named = |key: &str| manifest.get(key).and_then(serde_json::Value::as_str);
    if named("repository") != Some(repo)
        || named("tag") != Some(tag)
        || named("commit") != Some(commit)
    {
        return false;
    }
    let files: Vec<(Option<String>, Option<String>)> = if manifest_name == "packages.json" {
        match manifest.get("packages") {
            None => Vec::new(),
            Some(serde_json::Value::Array(packages)) => packages
                .iter()
                .map(|p| {
                    (
                        p.get("file")
                            .and_then(serde_json::Value::as_str)
                            .map(str::to_owned),
                        p.get("sha256")
                            .and_then(serde_json::Value::as_str)
                            .map(str::to_owned),
                    )
                })
                .collect(),
            Some(_) => return false,
        }
    } else {
        vec![(
            Some("source.bundle".to_owned()),
            named("bundle_sha256").map(str::to_owned),
        )]
    };
    for (rel, digest) in files {
        let (Some(rel), Some(digest)) = (rel, digest) else {
            return false;
        };
        if rel.is_empty() || rel.starts_with('/') || rel.split('/').any(|part| part == "..") {
            return false;
        }
        let path = out.join(&rel);
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            return false;
        };
        if !meta.is_file()
            || meta.file_type().is_symlink()
            || meta.uid() != seal_uid
            || meta.nlink() != 1
        {
            return false;
        }
        let Ok(bytes) = std::fs::read(&path) else {
            return false;
        };
        if crate::worker::pack::sha256_hex(&bytes) != digest {
            return false;
        }
    }
    true
}

#[cfg(not(unix))]
fn is_sealed(
    _dir: &Path,
    _manifest_name: &str,
    _repo: &str,
    _tag: &str,
    _commit: &str,
    _seal: Option<u32>,
) -> bool {
    false
}

#[cfg(unix)]
fn remove_tree(path: &Path) -> ChainResult<()> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::symlink_metadata(path)
        .map_err(|e| refuse(format!("cannot read {}: {e}", path.display())))?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return std::fs::remove_file(path)
            .map_err(|e| refuse(format!("cannot remove {}: {e}", path.display())));
    }
    let dev = meta.dev();
    let entries: Vec<PathBuf> = std::fs::read_dir(path)
        .map_err(|e| refuse(format!("cannot read {}: {e}", path.display())))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| refuse(format!("cannot read {}: {e}", path.display())))?
        .iter()
        .map(|entry| entry.path())
        .collect();
    for entry in entries {
        let entry_meta = std::fs::symlink_metadata(&entry)
            .map_err(|e| refuse(format!("cannot read {}: {e}", entry.display())))?;
        if entry_meta.is_dir() && !entry_meta.file_type().is_symlink() {
            if entry_meta.dev() != dev {
                return Err(refuse(format!(
                    "cannot remove {}: it crosses a filesystem boundary",
                    entry.display()
                )));
            }
            remove_tree(&entry)?;
        } else {
            std::fs::remove_file(&entry)
                .map_err(|e| refuse(format!("cannot remove {}: {e}", entry.display())))?;
        }
    }
    std::fs::remove_dir(path).map_err(|e| refuse(format!("cannot remove {}: {e}", path.display())))
}

/// Every entry under `dir` (and `dir` itself) without following any symlink: `(path, metadata)` pairs.
#[cfg(unix)]
fn walk_entries(dir: &Path) -> ChainResult<Vec<(PathBuf, std::fs::Metadata)>> {
    let meta = std::fs::symlink_metadata(dir)
        .map_err(|e| refuse(format!("cannot read {}: {e}", dir.display())))?;
    let mut out = vec![(dir.to_path_buf(), meta)];
    let mut stack = vec![dir.to_path_buf()];
    while let Some(current) = stack.pop() {
        let entries = std::fs::read_dir(&current)
            .map_err(|e| refuse(format!("cannot read {}: {e}", current.display())))?;
        for entry in entries {
            let entry =
                entry.map_err(|e| refuse(format!("cannot read {}: {e}", current.display())))?;
            let path = entry.path();
            let meta = std::fs::symlink_metadata(&path)
                .map_err(|e| refuse(format!("cannot read {}: {e}", path.display())))?;
            if meta.is_dir() && !meta.file_type().is_symlink() {
                stack.push(path.clone());
            }
            out.push((path, meta));
        }
    }
    Ok(out)
}

fn source_args(
    forge: &str,
    repo: &str,
    tag: &str,
    commit: &str,
    signer: &str,
    signature: &str,
    out: &Path,
) -> Vec<String> {
    [
        "release".to_owned(),
        "source".to_owned(),
        "--forge".to_owned(),
        forge.to_owned(),
        "--repo".to_owned(),
        repo.to_owned(),
        "--tag".to_owned(),
        tag.to_owned(),
        "--commit".to_owned(),
        commit.to_owned(),
        "--signer".to_owned(),
        signer.to_owned(),
        "--signature".to_owned(),
        signature.to_owned(),
        "--out".to_owned(),
        out.display().to_string(),
    ]
    .to_vec()
}

fn spool_args(
    repo: &str,
    tag: &str,
    commit: &str,
    source_out: &Path,
    fetch_owner: &str,
    out: &Path,
) -> Vec<String> {
    [
        "release".to_owned(),
        "spool".to_owned(),
        "--repo".to_owned(),
        repo.to_owned(),
        "--tag".to_owned(),
        tag.to_owned(),
        "--commit".to_owned(),
        commit.to_owned(),
        "--source".to_owned(),
        source_out.display().to_string(),
        "--fetch-owner".to_owned(),
        fetch_owner.to_owned(),
        "--out".to_owned(),
        out.display().to_string(),
    ]
    .to_vec()
}

#[allow(clippy::too_many_arguments)]
fn publish_args(
    forge: &str,
    repo: &str,
    tag: &str,
    commit: &str,
    signer: &str,
    signature: &str,
    permit: &str,
    state: &str,
    from: &Path,
    spool_owner: &str,
    dry: bool,
    journal: Option<(&str, &str, &str, &str)>,
    aur_known_hosts: &str,
) -> Vec<String> {
    let mut args = vec![
        "release".to_owned(),
        "publish".to_owned(),
        "--forge".to_owned(),
        forge.to_owned(),
        "--repo".to_owned(),
        repo.to_owned(),
        "--tag".to_owned(),
        tag.to_owned(),
        "--commit".to_owned(),
        commit.to_owned(),
        "--signer".to_owned(),
        signer.to_owned(),
        "--signature".to_owned(),
        signature.to_owned(),
        "--permit".to_owned(),
        permit.to_owned(),
        "--state".to_owned(),
        state.to_owned(),
        "--from".to_owned(),
        from.display().to_string(),
        "--build-owner".to_owned(),
        spool_owner.to_owned(),
    ];
    if dry {
        args.push("--dry-run".to_owned());
    }
    if let Some((journal_repo, journal_path, identity_name, identity_email)) = journal {
        args.extend([
            "--journal-repo".to_owned(),
            journal_repo.to_owned(),
            "--journal-path".to_owned(),
            journal_path.to_owned(),
            "--identity-name".to_owned(),
            identity_name.to_owned(),
            "--identity-email".to_owned(),
            identity_email.to_owned(),
        ]);
    }
    if !aur_known_hosts.is_empty() {
        args.extend(["--aur-known-hosts".to_owned(), aur_known_hosts.to_owned()]);
    }
    args
}

fn exit_code_of(status: std::process::ExitStatus) -> ExitCode {
    match status.code() {
        Some(code) => ExitCode::from(code as u8),
        None => ExitCode::FAILURE,
    }
}

fn spawn_cidr(program: &str, args: &[String]) -> ChainResult<ExitCode> {
    let status = std::process::Command::new(program)
        .args(args)
        .status()
        .map_err(|e| refuse(format!("cannot run {program}: {e}")))?;
    Ok(exit_code_of(status))
}

fn signature_of(text: &str) -> super::gates::Signature {
    use super::gates::Signature;
    match text {
        "commit" => Signature::Commit,
        _ => Signature::Tag,
    }
}

fn http_client() -> std::sync::Arc<dyn Http> {
    std::sync::Arc::new(cidf::http::Retry::new(
        cidf::http::Client::with(cidf::http::Settings {
            user_agent: concat!("cidr/", env!("CARGO_PKG_VERSION")).to_owned(),
            timeout: std::time::Duration::from_secs(3_600),
            limit: u64::MAX,
            ..cidf::http::Settings::default()
        }),
        std::time::Duration::from_secs(20),
    ))
}

/// An in-process run that failed: the error is printed as `main` would print it, and the code is 1.
fn failed_in_process(error: crate::Error) -> ExitCode {
    eprintln!("Error: {error}");
    ExitCode::FAILURE
}

fn run_source_in_process(
    forge: &str,
    repo: &str,
    tag: &str,
    commit: &str,
    signer: &str,
    signature: &str,
    out: PathBuf,
) -> ExitCode {
    use super::fetch;
    use std::time::Duration;
    let repo_id = match RepoId::parse(repo) {
        Ok(repo_id) => repo_id,
        Err(error) => return failed_in_process(error.into()),
    };
    let options = fetch::Options {
        forge: forge.to_owned(),
        repo: repo_id,
        tag: tag.to_owned(),
        commit: Some(commit.to_owned()),
        signer: signer.to_owned(),
        signature: signature_of(signature),
        branch: "main".to_owned(),
        ci_wait: Duration::from_secs(5400),
        ci_poll: Duration::from_secs(60),
        ci_workflow: "ci.yml".to_owned(),
        source_url: None,
        out,
    };
    let creds = Credentials::from_env().ok();
    match fetch::run(&options, creds.as_ref(), http_client()) {
        Ok(manifest) => {
            println!("{}\t{}", manifest.commit, manifest.tree);
            ExitCode::SUCCESS
        }
        Err(error) => failed_in_process(error),
    }
}

fn run_spool_in_process(
    repo: &str,
    tag: &str,
    commit: &str,
    source_out: PathBuf,
    fetch_owner: &str,
    out: PathBuf,
) -> ExitCode {
    use super::build;
    use std::time::Duration;
    let repo_id = match RepoId::parse(repo) {
        Ok(repo_id) => repo_id,
        Err(error) => return failed_in_process(error.into()),
    };
    let owner = match super::spool::resolve_owner(fetch_owner) {
        Ok(owner) => owner,
        Err(error) => return failed_in_process(error),
    };
    let options = build::Options {
        forge: String::new(),
        repo: repo_id,
        tag: tag.to_owned(),
        commit: Some(commit.to_owned()),
        signer: String::new(),
        signature: super::gates::Signature::Tag,
        branch: "main".to_owned(),
        ci_wait: Duration::from_secs(5400),
        ci_poll: Duration::from_secs(60),
        ci_workflow: "ci.yml".to_owned(),
        source_url: None,
        source: Some(super::spool::SpoolConfig {
            dir: source_out,
            owner,
            ancestors_also_owned_by: Vec::new(),
        }),
        out,
    };
    match build::run(&options, http_client()) {
        Ok(built) => {
            for (file, digest) in &built.files {
                println!("{file}\t{digest}");
            }
            ExitCode::SUCCESS
        }
        Err(error) => failed_in_process(error),
    }
}

#[allow(clippy::too_many_arguments)]
fn run_publish_in_process(
    forge: &str,
    repo: &str,
    tag: &str,
    commit: &str,
    signer: &str,
    signature: &str,
    permit: &str,
    state: &str,
    from: PathBuf,
    spool_owner: &str,
    dry: bool,
    journal: Option<(String, String, String, String)>,
    aur_known_hosts: &str,
) -> ExitCode {
    use super::dest::Endpoints;
    use std::time::Duration;
    let repo_id = match RepoId::parse(repo) {
        Ok(repo_id) => repo_id,
        Err(error) => return failed_in_process(error.into()),
    };
    let owner = match super::spool::resolve_owner(spool_owner) {
        Ok(owner) => owner,
        Err(error) => return failed_in_process(error),
    };
    let brain = match &journal {
        Some((journal_repo, journal_path, _, _)) => match RepoId::parse(journal_repo) {
            Ok(parsed) => Some((parsed, journal_path.clone())),
            Err(error) => return failed_in_process(error.into()),
        },
        None => None,
    };
    let identity = journal
        .as_ref()
        .map(|(_, _, name, email)| (name.clone(), email.clone()));
    let options = super::Options {
        forge: forge.to_owned(),
        repo: repo_id,
        tag: tag.to_owned(),
        commit: Some(commit.to_owned()),
        signer: signer.to_owned(),
        signature: signature_of(signature),
        branch: "main".to_owned(),
        permit: PathBuf::from(permit),
        state: PathBuf::from(state),
        from: Some(super::spool::SpoolConfig {
            dir: from,
            owner,
            ancestors_also_owned_by: Vec::new(),
        }),
        endpoints: Endpoints::default(),
        aur_known_hosts: (!aur_known_hosts.is_empty()).then(|| PathBuf::from(aur_known_hosts)),
        dry_run: dry,
        ci_wait: Duration::from_secs(5400),
        ci_poll: Duration::from_secs(60),
        ci_workflow: "ci.yml".to_owned(),
        pace: Duration::from_secs(20),
        visible_tries: 30,
        visible_delay: Duration::from_secs(10),
        retry_after: 300,
        brain,
        identity,
        run: format!("{}-{}", super::unix_now(), std::process::id()),
    };
    if let Err(error) = options.check_addresses() {
        return failed_in_process(error);
    }
    let creds = match Credentials::from_env() {
        Ok(creds) => creds,
        Err(error) => return failed_in_process(error),
    };
    match super::run(&options, &creds, http_client()) {
        Ok(report) => {
            for line in report.lines() {
                println!("{line}");
            }
            ExitCode::from(report.exit_code())
        }
        Err(error) => failed_in_process(error),
    }
}

/// `systemctl show -p Result --value <unit>`: the trimmed standard output, empty when the probe fails.
fn systemctl_result(unit: &str) -> String {
    match std::process::Command::new("systemctl")
        .args(["show", "-p", "Result", "--value", unit])
        .output()
    {
        Ok(output) if output.status.success() => {
            String::from_utf8_lossy(&output.stdout).trim().to_owned()
        }
        _ => String::new(),
    }
}

/// The failure reason of `unit` from `$RC_LOGS/<unit>.log`, when the unit's name is a chain unit's and the log is a plain file.
fn log_reason(get: &dyn Fn(&str) -> Option<String>, unit: &str) -> String {
    let logs = opt(get, "RC_LOGS");
    if logs.is_empty() || !valid_chain_unit(unit) {
        return String::new();
    }
    let path = PathBuf::from(logs).join(format!("{unit}.log"));
    let Ok(meta) = std::fs::symlink_metadata(&path) else {
        return String::new();
    };
    if !meta.is_file() || meta.file_type().is_symlink() {
        return String::new();
    }
    let Ok(bytes) = std::fs::read(&path) else {
        return String::new();
    };
    reason_from_log(&String::from_utf8_lossy(&bytes))
}

fn execute(
    mode: &str,
    commit: &str,
    get: &dyn Fn(&str) -> Option<String>,
    http: &dyn Http,
) -> ChainResult<ExitCode> {
    if !MODES.contains(&mode) {
        return Err(refuse(
            "usage: release-chain source|spool|publish|dry|prepare-source|prepare-spool|seal-source|seal-spool|failed <40 hex commit>",
        ));
    }
    if !valid_commit(commit) {
        return Err(refuse("the instance is not a 40 hex commit"));
    }
    for name in [
        "RC_REQUESTS",
        "RC_PERMIT",
        "RC_FORGE",
        "RC_SIGNER",
        "RC_SIGNATURE",
    ] {
        need(get, name)?;
    }
    let forge = opt(get, "RC_FORGE");
    let signer = opt(get, "RC_SIGNER");
    let signature = opt(get, "RC_SIGNATURE");
    if signature != "commit" && signature != "tag" {
        return Err(refuse(format!(
            "RC_SIGNATURE is commit or tag, not {signature}"
        )));
    }
    let permit_path = opt(get, "RC_PERMIT");

    let request_path = PathBuf::from(opt(get, "RC_REQUESTS")).join(commit);
    let request_meta = std::fs::symlink_metadata(&request_path);
    if !request_meta.is_ok_and(|m| m.is_file() && !m.file_type().is_symlink()) {
        return Err(refuse(format!(
            "there is no request file {}",
            request_path.display()
        )));
    }
    let request_text = std::fs::read_to_string(&request_path).map_err(|_| {
        refuse(format!(
            "there is no request file {}",
            request_path.display()
        ))
    })?;
    let repo = field(&request_text, "REPO").unwrap_or_default();
    let tag = field(&request_text, "TAG").unwrap_or_default();
    if !valid_repo(&repo) {
        return Err(refuse(
            "the request names no repository of the shape owner/name",
        ));
    }
    if !valid_tag(&tag) {
        return Err(refuse(
            "the request names no release tag (TAG=<program->v<major>.<minor>.<patch>[-pre])",
        ));
    }
    println!("release-chain: {mode} repository {repo} tag {tag} commit {commit}");

    // The repository must be in the owner's permit, before any credential is read and before cidr starts — for `failed` too.
    let permitted = std::fs::read_to_string(&permit_path)
        .ok()
        .and_then(|text| Permit::parse(&text).ok())
        .is_some_and(|permit| permit.entry(&repo).is_some());
    if !permitted {
        return Err(refuse(format!(
            "{repo} is not in the owner's permit ({permit_path}): nothing is fetched, built or published for it"
        )));
    }

    let seal = seal_uid(get);
    let cidr_program = opt(get, "RC_CIDR");

    match mode {
        "prepare-source" | "prepare-spool" => prepare(mode, commit, get, &repo, &tag, seal),
        "seal-source" | "seal-spool" => seal_mode(mode, commit, get, &repo, &tag, seal),
        "source" => {
            let dir = instance_dir(get, "source", commit)?;
            if is_sealed(&dir, "source.json", &repo, &tag, commit, seal) {
                println!("release-chain: the sealed source of {commit} is reused");
                return Ok(ExitCode::SUCCESS);
            }
            let out = dir.join("out");
            let args = source_args(&forge, &repo, &tag, commit, &signer, &signature, &out);
            if !cidr_program.is_empty() {
                spawn_cidr(&cidr_program, &args)
            } else {
                Ok(run_source_in_process(
                    &forge, &repo, &tag, commit, &signer, &signature, out,
                ))
            }
        }
        "spool" => {
            let fetch_owner = need(get, "RC_SOURCE_OWNER")?;
            let dir = instance_dir(get, "spool", commit)?;
            if is_sealed(&dir, "packages.json", &repo, &tag, commit, seal) {
                println!(
                    "release-chain: the sealed spool of {commit} is reused: nothing is built again"
                );
                return Ok(ExitCode::SUCCESS);
            }
            // The build's home is private to this start: no cache of an earlier build can be planted in it.
            let home = need(get, "HOME")?;
            std::fs::create_dir_all(&home)
                .map_err(|e| refuse(format!("cannot make HOME {home}: {e}")))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o700))
                    .map_err(|e| refuse(format!("cannot set the mode of HOME {home}: {e}")))?;
            }
            let source_out = instance_dir(get, "source", commit)?.join("out");
            let out = dir.join("out");
            let args = spool_args(&repo, &tag, commit, &source_out, &fetch_owner, &out);
            if !cidr_program.is_empty() {
                spawn_cidr(&cidr_program, &args)
            } else {
                Ok(run_spool_in_process(
                    &repo,
                    &tag,
                    commit,
                    source_out,
                    &fetch_owner,
                    out,
                ))
            }
        }
        "publish" | "dry" => {
            let spool_owner = need(get, "RC_SPOOL_OWNER")?;
            let state = need(get, "RC_STATE")?;
            let dry = mode == "dry";
            let journal_repo = opt(get, "RC_JOURNAL_REPO");
            let journal = if journal_repo.is_empty() {
                None
            } else {
                Some((
                    journal_repo,
                    need(get, "RC_JOURNAL_PATH")?,
                    need(get, "RC_IDENTITY_NAME")?,
                    need(get, "RC_IDENTITY_EMAIL")?,
                ))
            };
            let aur_known_hosts = opt(get, "RC_AUR_KNOWN_HOSTS");
            let from = instance_dir(get, "spool", commit)?.join("out");
            let args = publish_args(
                &forge,
                &repo,
                &tag,
                commit,
                &signer,
                &signature,
                &permit_path,
                &state,
                &from,
                &spool_owner,
                dry,
                journal
                    .as_ref()
                    .map(|(a, b, c, d)| (a.as_str(), b.as_str(), c.as_str(), d.as_str())),
                &aur_known_hosts,
            );
            if !cidr_program.is_empty() {
                spawn_cidr(&cidr_program, &args)
            } else {
                Ok(run_publish_in_process(
                    &forge,
                    &repo,
                    &tag,
                    commit,
                    &signer,
                    &signature,
                    &permit_path,
                    &state,
                    from,
                    &spool_owner,
                    dry,
                    journal,
                    &aur_known_hosts,
                ))
            }
        }
        "failed" => failed_mode(commit, &repo, get, http),
        _ => unreachable!("the mode was checked"),
    }
}

#[cfg(unix)]
fn prepare(
    mode: &str,
    commit: &str,
    get: &dyn Fn(&str) -> Option<String>,
    repo: &str,
    tag: &str,
    seal: Option<u32>,
) -> ChainResult<ExitCode> {
    use std::os::unix::fs::PermissionsExt;
    let kind = mode.strip_prefix("prepare-").unwrap_or(mode);
    let dir = instance_dir(get, kind, commit)?;
    let owner_spec = match kind {
        "source" => need(get, "RC_SOURCE_OWNER")?,
        _ => need(get, "RC_SPOOL_OWNER")?,
    };
    let group_spec = need(get, "RC_GROUP")?;
    let owner = super::spool::resolve_owner(&owner_spec).map_err(|e| refuse(e.to_string()))?;
    let group = resolve_group(&group_spec)?;
    if std::fs::symlink_metadata(&dir).is_ok() {
        if is_sealed(&dir, manifest_of(kind), repo, tag, commit, seal) {
            println!(
                "release-chain: a sealed {kind} of {commit} is there: it is reused, not made again"
            );
            return Ok(ExitCode::SUCCESS);
        }
        // An unsealed or other leftover: only this commit's own directory, nothing across a mount.
        remove_tree(&dir)?;
    }
    std::fs::create_dir_all(&dir)
        .map_err(|e| refuse(format!("cannot make {}: {e}", dir.display())))?;
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o750))
        .map_err(|e| refuse(format!("cannot set the mode of {}: {e}", dir.display())))?;
    std::os::unix::fs::chown(&dir, Some(owner), Some(group))
        .map_err(|e| refuse(format!("cannot own {}: {e}", dir.display())))?;
    Ok(ExitCode::SUCCESS)
}

#[cfg(not(unix))]
fn prepare(
    _mode: &str,
    _commit: &str,
    _get: &dyn Fn(&str) -> Option<String>,
    _repo: &str,
    _tag: &str,
    _seal: Option<u32>,
) -> ChainResult<ExitCode> {
    Err(refuse(
        "the root steps of the release chain run on a unix host only",
    ))
}

#[cfg(unix)]
fn seal_mode(
    mode: &str,
    commit: &str,
    get: &dyn Fn(&str) -> Option<String>,
    repo: &str,
    tag: &str,
    seal: Option<u32>,
) -> ChainResult<ExitCode> {
    use std::io::Write;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
    let kind = mode.strip_prefix("seal-").unwrap_or(mode);
    let dir = instance_dir(get, kind, commit)?;
    let manifest_name = manifest_of(kind);
    let group_spec = need(get, "RC_GROUP")?;
    let group = resolve_group(&group_spec)?;
    let dir_meta = std::fs::symlink_metadata(&dir);
    if !dir_meta.is_ok_and(|m| m.is_dir() && !m.file_type().is_symlink()) {
        return Err(refuse(format!(
            "there is no directory {} to seal",
            dir.display()
        )));
    }
    if is_sealed(&dir, manifest_name, repo, tag, commit, seal) {
        println!("release-chain: the {kind} of {commit} was sealed already");
        return Ok(ExitCode::SUCCESS);
    }
    let manifest_path = dir.join("out").join(manifest_name);
    if !owned_plain(&manifest_path) {
        return Err(refuse(format!(
            "nothing to seal: {} is not there",
            manifest_path.display()
        )));
    }
    let seal_uid = seal.ok_or_else(|| {
        refuse(format!(
            "RC_SEAL_UID {:?} is not a uid",
            get("RC_SEAL_UID").unwrap_or_default()
        ))
    })?;
    let entries = walk_entries(&dir)?;
    // A file with a second name could be a file of someone else: chown would reach it.
    for (path, meta) in &entries {
        if meta.is_file() && meta.nlink() > 1 {
            return Err(refuse(format!(
                "a file under {} has more than one link: not sealed",
                dir.display()
            )));
        }
        let _ = path;
    }
    let sealed_path = dir.join("SEALED");
    if let Ok(meta) = std::fs::symlink_metadata(&sealed_path) {
        if meta.file_type().is_symlink() || !meta.is_file() {
            return Err(refuse(format!(
                "{} is not a regular file: not sealed",
                sealed_path.display()
            )));
        }
    }
    for (path, _) in &entries {
        std::os::unix::fs::lchown(path, Some(seal_uid), Some(group))
            .map_err(|e| refuse(format!("cannot own {}: {e}", path.display())))?;
    }
    for (path, meta) in &entries {
        if !meta.file_type().is_symlink() {
            let mode_bits = meta.mode() & !0o022;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode_bits))
                .map_err(|e| refuse(format!("cannot set the mode of {}: {e}", path.display())))?;
        }
    }
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o750))
        .map_err(|e| refuse(format!("cannot set the mode of {}: {e}", dir.display())))?;
    match std::fs::remove_file(&sealed_path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            return Err(refuse(format!(
                "cannot replace {}: {e}",
                sealed_path.display()
            )));
        }
    }
    let mut sealed_file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o644)
        .open(&sealed_path)
        .map_err(|e| refuse(format!("cannot create {}: {e}", sealed_path.display())))?;
    sealed_file
        .write_all(format!("sealed repository {repo} tag {tag} commit {commit}\n").as_bytes())
        .map_err(|e| refuse(format!("cannot write {}: {e}", sealed_path.display())))?;
    std::fs::set_permissions(&sealed_path, std::fs::Permissions::from_mode(0o644)).map_err(
        |e| {
            refuse(format!(
                "cannot set the mode of {}: {e}",
                sealed_path.display()
            ))
        },
    )?;
    std::os::unix::fs::lchown(&sealed_path, Some(seal_uid), Some(group))
        .map_err(|e| refuse(format!("cannot own {}: {e}", sealed_path.display())))?;
    println!("release-chain: {kind} of {commit} sealed");
    Ok(ExitCode::SUCCESS)
}

#[cfg(unix)]
fn owned_plain(path: &Path) -> bool {
    std::fs::symlink_metadata(path)
        .is_ok_and(|meta| meta.is_file() && !meta.file_type().is_symlink())
}

#[cfg(not(unix))]
fn seal_mode(
    _mode: &str,
    _commit: &str,
    _get: &dyn Fn(&str) -> Option<String>,
    _repo: &str,
    _tag: &str,
    _seal: Option<u32>,
) -> ChainResult<ExitCode> {
    Err(refuse(
        "the root steps of the release chain run on a unix host only",
    ))
}

fn failed_mode(
    commit: &str,
    repo: &str,
    get: &dyn Fn(&str) -> Option<String>,
    http: &dyn Http,
) -> ChainResult<ExitCode> {
    let creds_dir = need(get, "CREDENTIALS_DIRECTORY")?;
    let creds = Credentials::in_dir(Path::new(&creds_dir));
    let secret = creds.read(FORGE_WRITE).map_err(|e| refuse(e.to_string()))?;
    let forge = opt(get, "RC_FORGE");

    // A failed fetch or build reaches the handler as the dependency failure of the publish unit (its result is then
    // "success"): name the unit that failed from systemd.
    let mut unit = {
        let value = opt(get, "MONITOR_UNIT");
        if value.is_empty() {
            "a unit".to_owned()
        } else {
            value
        }
    };
    let mut result = {
        let value = opt(get, "MONITOR_SERVICE_RESULT");
        if value.is_empty() {
            "failed".to_owned()
        } else {
            value
        }
    };
    if result == "success" || result == "failed" {
        for prefix in ["cidrsource", "cidrspool"] {
            let probed = systemctl_result(&format!("{prefix}@{commit}.service"));
            if !probed.is_empty() && probed != "success" {
                unit = format!("{prefix}@{commit}.service");
                result = probed;
                break;
            }
        }
        if result == "success" {
            unit = "a unit of the chain".to_owned();
            result = "failed before the publish unit ran".to_owned();
        }
    }

    let reason = log_reason(get, &unit);
    let why_full = format!(
        "release chain: {} {}{}",
        unit.split('@').next().unwrap_or(&unit),
        result,
        if reason.is_empty() {
            String::new()
        } else {
            format!(": {reason}")
        }
    );
    let why: String = why_full.chars().take(140).collect();

    // The forge address must be one a credential may be sent to: https, or plain http to this machine alone.
    super::require_https("--forge", &forge, &[]).map_err(|e| refuse(e.to_string()))?;

    let url = format!(
        "{}/api/v1/repos/{repo}/statuses/{commit}",
        forge.trim_end_matches('/')
    );
    let body = serde_json::json!({
        "state": "failure",
        "context": "release-publish",
        "description": why,
    });
    // The key reaches the forge as a header of this request, never as an argument or printed text.
    let request = Request::new(Method::Post, url)
        .header("Authorization", format!("token {}", secret.expose()))
        .json(&body);
    // A status that cannot be posted is only logged.
    let code = match http.send(&request) {
        Ok(response) => response.status.to_string(),
        Err(_) => "000".to_owned(),
    };
    println!("release-chain: failure status of {commit} on {repo}: HTTP {code}: {why_full}");
    Ok(ExitCode::SUCCESS)
}

/// Run the chain from the environment, as the units invoke it: refusals print `release-chain: REFUSED: ...` and exit 2.
pub fn run_from_env(mode: &str, commit: &str) -> ExitCode {
    let http = cidf::http::Client::with(cidf::http::Settings {
        user_agent: concat!("cidr/", env!("CARGO_PKG_VERSION")).to_owned(),
        timeout: std::time::Duration::from_secs(30),
        ..cidf::http::Settings::default()
    });
    match execute(mode, commit, &|name| std::env::var(name).ok(), &http) {
        Ok(code) => code,
        Err(Refused(message)) => {
            eprintln!("release-chain: REFUSED: {message}");
            ExitCode::from(2)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::sync::Mutex;

    fn env_of(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: BTreeMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |name: &str| map.get(name).cloned()
    }

    const COMMIT: &str = "1111111111111111111111111111111111111111";

    struct FakeHttp {
        sent: Mutex<Vec<Request>>,
        status: u16,
    }

    impl FakeHttp {
        fn new(status: u16) -> FakeHttp {
            FakeHttp {
                sent: Mutex::new(Vec::new()),
                status,
            }
        }

        fn requests(&self) -> Vec<Request> {
            self.sent.lock().unwrap().clone()
        }
    }

    impl Http for FakeHttp {
        fn send(&self, request: &Request) -> cidf::Result<cidf::http::Response> {
            self.sent.lock().unwrap().push(request.clone());
            Ok(cidf::http::Response {
                status: self.status,
                headers: Vec::new(),
                body: Vec::new(),
                url: request.url.clone(),
            })
        }
    }

    fn base_env(dir: &Path) -> Vec<(String, String)> {
        std::fs::create_dir_all(dir.join("req")).unwrap();
        std::fs::write(
            dir.join("req").join(COMMIT),
            "REPO=org-a/prog\nTAG=v0.1.0\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("permit.toml"),
            "schema = 1\n\n[[repository]]\nname = \"org-a/prog\"\nchannels = []\n",
        )
        .unwrap();
        vec![
            ("RC_REQUESTS".into(), dir.join("req").display().to_string()),
            (
                "RC_PERMIT".into(),
                dir.join("permit.toml").display().to_string(),
            ),
            ("RC_FORGE".into(), "https://forge.example".into()),
            ("RC_SIGNER".into(), "signer".into()),
            ("RC_SIGNATURE".into(), "commit".into()),
            ("RC_SOURCE".into(), dir.join("source").display().to_string()),
            ("RC_SPOOL".into(), dir.join("spool").display().to_string()),
        ]
    }

    fn run_with(pairs: Vec<(String, String)>, http: &dyn Http) -> Result<ExitCode, String> {
        let map: BTreeMap<String, String> = pairs.into_iter().collect();
        let get = |name: &str| map.get(name).cloned();
        // `failed` reports through HTTP; a refusal of the permit or request must not reach it.
        execute("failed", COMMIT, &get, http).map_err(|Refused(message)| message)
    }

    #[test]
    fn commit_repo_and_tag_shapes_are_checked_as_the_shell_checked_them() {
        for ok in [COMMIT, "0123456789abcdef0123456789abcdef01234567"] {
            assert!(valid_commit(ok), "{ok}");
        }
        for bad in [
            "1234",
            "1111111111111111111111111111111111111AAA",
            "11111111111111111111111111111111111111111",
            "g111111111111111111111111111111111111111",
            "",
        ] {
            assert!(!valid_commit(bad), "{bad}");
        }
        for ok in ["org-a/prog", "o/other", "a.b_c-d/e.f_g-h"] {
            assert!(valid_repo(ok), "{ok}");
        }
        for bad in [
            "org-a/prog/../x",
            "chqn",
            "../x",
            "a/b/c",
            "a/",
            "/b",
            "a b/c",
            "a//b",
            "",
        ] {
            assert!(!valid_repo(bad), "{bad}");
        }
        for ok in [
            "v0.1.0",
            "v0.1.1",
            "tray-v1.2.3-rc.1",
            "netipv6-v0.1.1",
            "netevents-v0.1.1",
            "v10.20.30-alpha.1",
        ] {
            assert!(valid_tag(ok), "{ok}");
        }
        for bad in [
            "aur/1.0-1",
            "main",
            "v1.0",
            "v1.0.0 --out /etc",
            "v1.0.0-",
            "V1.0.0",
            "tray-1.2.3",
            "-v1.2.3",
            "Tray-v1.2.3",
            "v1.2",
            "v1.2.3.4",
            "",
        ] {
            assert!(!valid_tag(bad), "{bad}");
        }
    }

    #[test]
    fn a_group_name_is_found_in_a_group_file() {
        let group = "root:x:0:\nchain:x:991:1111:2222\n";
        assert_eq!(group_from_group(group, "chain"), Some(991));
        assert_eq!(group_from_group(group, "nobody"), None);
        assert_eq!(resolve_group("4242").unwrap(), 4242);
    }

    #[test]
    fn the_request_fields_are_the_first_line_of_each_key() {
        let text = "REPO=org-a/prog\nTAG=v0.1.0\nREPO=org-b/other\n";
        assert_eq!(field(text, "REPO").as_deref(), Some("org-a/prog"));
        assert_eq!(field(text, "TAG").as_deref(), Some("v0.1.0"));
        assert_eq!(field("TAG=v0.1.0\n", "REPO"), None);
    }

    #[test]
    fn the_reason_of_a_run_is_its_last_refusal_and_nothing_older() {
        let text = [
            "release-chain: source repository org-a/prog tag v0.1.0 commit X",
            "Error: an older run refused for a reason that must not be posted again",
            "release-chain: source repository org-a/prog tag v0.1.0 commit X",
            "cidr release source: gate signature: verified (signer)",
            "Error: --forge \"http://forge.invalid\" is not an https address",
            "cidr release source: gate main: X is on it",
            "some later noise",
        ]
        .join("\n");
        let reason = reason_from_log(&text);
        assert!(
            reason.starts_with("--forge \"http://forge.invalid\""),
            "{reason}"
        );
        assert!(!reason.contains("gate main") && !reason.contains("older run"));

        let clean = [
            "release-chain: source repository org-a/prog tag v0.1.0 commit X",
            "Error: an older run refused",
            "release-chain: source repository org-a/prog tag v0.1.0 commit X",
            "cidr release source: gate signature: verified (signer)",
        ]
        .join("\n");
        assert_eq!(reason_from_log(&clean), "");

        let refused_chain = [
            "release-chain: source repository org-a/prog tag v0.1.0 commit X",
            "release-chain: REFUSED: the first one",
            "release-chain: REFUSED: the tag names another commit",
        ]
        .join("\n");
        assert_eq!(
            reason_from_log(&refused_chain),
            "the tag names another commit"
        );
    }

    #[test]
    fn a_reason_is_printable_one_line_and_cut_at_100_characters() {
        let long = format!("Error: {}\t{}", "x".repeat(150), "y");
        let text =
            format!("release-chain: dry repository org-a/prog tag v0.1.0 commit X\n{long}\n");
        let reason = reason_from_log(&text);
        assert_eq!(reason.chars().count(), 100);
        assert!(!reason.contains('\t'));
    }

    #[test]
    fn only_chain_unit_names_may_name_a_log() {
        for ok in [
            "cidrsource@1111111111111111111111111111111111111111.service",
            "cidrspool@0123456789abcdef0123456789abcdef01234567.service",
            "cidrpublish@0123456789abcdef0123456789abcdef01234567.service",
            "cidrpublishdry@0123456789abcdef0123456789abcdef01234567.service",
        ] {
            assert!(valid_chain_unit(ok), "{ok}");
        }
        for bad in [
            "../secret",
            "cidrsource@x.service",
            "cidrsource@0123456789ABCDEF0123456789abcdef01234567.service",
            "other@0123456789abcdef0123456789abcdef01234567.service",
            "cidrsource@0123456789abcdef0123456789abcdef01234567.service.log",
        ] {
            assert!(!valid_chain_unit(bad), "{bad}");
        }
    }

    #[test]
    fn each_roles_arguments_are_exactly_its_own() {
        let out = Path::new("/srv/source").join("out");
        assert_eq!(
            source_args(
                "https://forge.example",
                "org-a/prog",
                "v0.1.0",
                COMMIT,
                "signer",
                "commit",
                &out
            )
            .join(" "),
            format!(
                "release source --forge https://forge.example --repo org-a/prog --tag v0.1.0 --commit {COMMIT} --signer signer --signature commit --out {}",
                out.display()
            )
        );
        let spool = spool_args(
            "org-a/prog",
            "v0.1.0",
            COMMIT,
            Path::new("/srv/source/out"),
            "fetchacct",
            Path::new("/srv/spool/out"),
        );
        assert_eq!(
            spool.join(" "),
            format!(
                "release spool --repo org-a/prog --tag v0.1.0 --commit {COMMIT} --source /srv/source/out --fetch-owner fetchacct --out /srv/spool/out"
            )
        );
        for forbidden in ["--forge", "--signer", "--signature", "--source-url"] {
            assert!(!spool.iter().any(|arg| arg == forbidden), "{forbidden}");
        }

        let from = Path::new("/srv/spool/out");
        let base = publish_args(
            "https://forge.example",
            "org-a/prog",
            "v0.1.0",
            COMMIT,
            "signer",
            "commit",
            "/srv/permit.toml",
            "/srv/state",
            from,
            "buildacct",
            false,
            Some((
                "j/journal",
                "releases/journal.jsonl",
                "N",
                "n@example.invalid",
            )),
            "",
        )
        .join(" ");
        assert_eq!(
            base,
            format!(
                "release publish --forge https://forge.example --repo org-a/prog --tag v0.1.0 --commit {COMMIT} --signer signer --signature commit --permit /srv/permit.toml --state /srv/state --from /srv/spool/out --build-owner buildacct --journal-repo j/journal --journal-path releases/journal.jsonl --identity-name N --identity-email n@example.invalid"
            )
        );
        let dry = publish_args(
            "https://forge.example",
            "org-a/prog",
            "v0.1.0",
            COMMIT,
            "signer",
            "commit",
            "/srv/permit.toml",
            "/srv/state",
            from,
            "buildacct",
            true,
            Some((
                "j/journal",
                "releases/journal.jsonl",
                "N",
                "n@example.invalid",
            )),
            "/srv/known_hosts",
        )
        .join(" ");
        assert_eq!(
            dry.replace(" --dry-run", "")
                .replace(" --aur-known-hosts /srv/known_hosts", ""),
            base
        );
        assert!(dry.contains(" --aur-known-hosts /srv/known_hosts"));
    }

    #[test]
    fn failed_posts_the_failure_status_with_the_key_as_a_header_only() {
        let dir = tempfile::tempdir().unwrap();
        let mut pairs = base_env(dir.path());
        let creds = dir.path().join("cred");
        std::fs::create_dir_all(&creds).unwrap();
        std::fs::write(creds.join("forge-write"), "test-token-value\n").unwrap();
        pairs.push(("CREDENTIALS_DIRECTORY".into(), creds.display().to_string()));
        pairs.push(("MONITOR_UNIT".into(), "cidrspool@x.service".into()));
        pairs.push(("MONITOR_SERVICE_RESULT".into(), "timeout".into()));

        let http = FakeHttp::new(201);
        let code = run_with(pairs, &http).unwrap();
        assert_eq!(code, ExitCode::SUCCESS);
        let sent = http.requests();
        assert_eq!(sent.len(), 1);
        let request = &sent[0];
        assert_eq!(request.method, Method::Post);
        assert_eq!(
            request.url,
            format!("https://forge.example/api/v1/repos/org-a/prog/statuses/{COMMIT}")
        );
        assert!(request
            .headers
            .iter()
            .any(|(name, value)| name == "Authorization" && value == "token test-token-value"));
        let body: serde_json::Value =
            serde_json::from_slice(request.body.as_ref().unwrap()).unwrap();
        assert_eq!(body["state"], "failure");
        assert_eq!(body["context"], "release-publish");
        assert_eq!(body["description"], "release chain: cidrspool timeout");
    }

    #[test]
    fn failed_for_a_repository_outside_the_permit_posts_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let mut pairs = base_env(dir.path());
        std::fs::write(
            dir.path().join("req").join(COMMIT),
            "REPO=x/outside\nTAG=v0.1.0\n",
        )
        .unwrap();
        let creds = dir.path().join("cred");
        std::fs::create_dir_all(&creds).unwrap();
        std::fs::write(creds.join("forge-write"), "test-token-value\n").unwrap();
        pairs.push(("CREDENTIALS_DIRECTORY".into(), creds.display().to_string()));

        let http = FakeHttp::new(201);
        let error = run_with(pairs, &http).unwrap_err();
        assert!(error.contains("not in the owner's permit"), "{error}");
        assert!(http.requests().is_empty());
    }

    #[test]
    fn a_bad_mode_is_refused_before_anything_else() {
        let get = env_of(&[]);
        let http = FakeHttp::new(201);
        let error = execute("fetch", COMMIT, &get, &http)
            .expect_err("refused")
            .0;
        assert!(error.contains("usage:"), "{error}");
        let error = execute("source", "1234", &get, &http)
            .expect_err("refused")
            .0;
        assert!(error.contains("40 hex"), "{error}");
    }
}
