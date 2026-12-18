//! The AUR: the release's `PKGBUILD` and `.SRCINFO`, pushed as they are to the package's git repository.
//!
//! The AUR's interface is git over ssh (and an RPC to read what is published). The key is a credential file; it is copied to a
//! file of the unit's own scratch directory with the newline ssh wants and removed afterwards, and it never goes into an
//! argument or the environment. Identity: the recipe at the head of the AUR repository is the release's two files.
use super::super::engine::{Destination, Observed, UploadError};
use super::super::secret::{Secret, AUR_PUSH};
use super::{get, unverifiable, Endpoints};
use crate::worker::pack::sha256_hex;
use crate::{Error, Result};
use cidf::http::Http;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;

pub struct Aur {
    pub http: Arc<dyn Http>,
    pub endpoints: Endpoints,
    pub name: String,
    /// `pkgver-pkgrel`.
    pub version: String,
    pub pkgbuild: Vec<u8>,
    pub srcinfo: Vec<u8>,
    /// The scratch directory of this destination.
    pub work: PathBuf,
    pub author: (String, String),
    /// The release the recipe packages, for the commit message.
    pub release: String,
}

/// The checks that need no network, before the destination exists: the recipe is the version released and its source is the
/// canonical one.
pub fn check_recipe(
    name: &str,
    version: &str,
    srcinfo: &[u8],
    canonical: Option<&str>,
    tag_exists: bool,
) -> Result<()> {
    let text = String::from_utf8_lossy(srcinfo);
    let (pkgver, pkgrel) = version
        .rsplit_once('-')
        .ok_or_else(|| Error::Refused(format!("{version:?} is not pkgver-pkgrel")))?;
    let has = |line: String| text.lines().any(|l| l == line);
    if !has(format!("\tpkgver = {pkgver}")) || !has(format!("\tpkgrel = {pkgrel}")) {
        return Err(Error::Refused(format!("the .SRCINFO is not {version}")));
    }
    let canonical = canonical.ok_or_else(|| {
        Error::Refused(format!(
            "the permit names no canonical source for the AUR package {name}"
        ))
    })?;
    if !has(format!("\tsource = {name}::{canonical}#tag=v{pkgver}")) {
        return Err(Error::Refused(format!(
            "the recipe's source is not the canonical {canonical}#tag=v{pkgver}"
        )));
    }
    if !tag_exists {
        return Err(Error::Refused(format!(
            "the recipe builds tag v{pkgver}, which the repository does not have"
        )));
    }
    Ok(())
}

/// `pkgver-pkgrel` order: dotted numbers compare as numbers, anything else as text.
pub fn newer(a: &str, b: &str) -> bool {
    let key = |text: &str| -> Vec<(u64, String)> {
        text.split(['.', '-', '_', '+'])
            .map(|part| match part.parse::<u64>() {
                Ok(n) => (n, String::new()),
                Err(_) => (0, part.to_owned()),
            })
            .collect()
    };
    key(a) > key(b)
}

fn git(
    dir: &Path,
    work: &Path,
    args: &[&str],
    ssh: Option<&str>,
) -> std::result::Result<String, String> {
    let mut command = Command::new("git");
    command
        .current_dir(dir)
        .args(args)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", work)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .stdin(Stdio::null());
    if let Some(ssh) = ssh {
        command.env("GIT_SSH_COMMAND", ssh);
    }
    let output = command
        .output()
        .map_err(|e| format!("cannot run git: {e}"))?;
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    } else {
        Err(String::from_utf8_lossy(&output.stderr).trim().to_owned())
    }
}

impl Aur {
    fn clone_into(&self, url: &str, name: &str) -> std::result::Result<PathBuf, String> {
        std::fs::create_dir_all(&self.work).map_err(|e| e.to_string())?;
        let target = self.work.join(name);
        let _ = std::fs::remove_dir_all(&target);
        git(
            &self.work,
            &self.work,
            &["clone", "--quiet", "--depth", "1", url, name],
            None,
        )?;
        Ok(target)
    }

    fn read_url(&self) -> String {
        format!(
            "{}/{}.git",
            self.endpoints.aur_read.trim_end_matches('/'),
            self.name
        )
    }
}

impl Destination for Aur {
    fn id(&self) -> String {
        format!("aur:{}", self.name)
    }
    fn registry(&self) -> &str {
        "aur"
    }
    fn credential(&self) -> Option<&'static str> {
        Some(AUR_PUSH)
    }
    fn name(&self) -> String {
        self.name.clone()
    }
    fn version(&self) -> String {
        self.version.clone()
    }
    fn expected(&self) -> String {
        format!(
            "sha256:{}",
            sha256_hex(&[self.pkgbuild.as_slice(), b"\0", self.srcinfo.as_slice()].concat())
        )
    }

    fn observe(&self) -> Result<Observed> {
        let url = format!(
            "{}/info?arg%5B%5D={}",
            self.endpoints.aur_rpc.trim_end_matches('/'),
            self.name
        );
        let answer = get(&*self.http, &url, &[])?;
        if answer.status != 200 {
            return Ok(unverifiable(format!(
                "the AUR RPC answered {}",
                answer.status
            )));
        }
        let Ok(document) = answer.json() else {
            return Ok(unverifiable("the AUR RPC's answer is not JSON"));
        };
        if document["resultcount"].as_u64() == Some(0) {
            return Ok(Observed::NameUnknown);
        }
        let published = document["results"][0]["Version"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        if published != self.version {
            // Never a downgrade.
            return Ok(if newer(&published, &self.version) {
                Observed::Different(format!("the AUR carries the newer {published}"))
            } else {
                Observed::VersionAbsent
            });
        }
        // The version is there: it is the same only if the recipe is these two files.
        let dir = match self.clone_into(&self.read_url(), "observe") {
            Ok(dir) => dir,
            Err(why) => {
                return Ok(unverifiable(format!(
                    "cannot read the AUR repository: {why}"
                )))
            }
        };
        let held = (
            std::fs::read(dir.join("PKGBUILD")),
            std::fs::read(dir.join(".SRCINFO")),
        );
        Ok(match held {
            (Ok(a), Ok(b)) if a == self.pkgbuild && b == self.srcinfo => Observed::Same,
            (Ok(a), Ok(b)) => Observed::Different(format!(
                "sha256:{}",
                sha256_hex(&[a.as_slice(), b"\0", b.as_slice()].concat())
            )),
            _ => unverifiable("the AUR repository holds no PKGBUILD and .SRCINFO"),
        })
    }

    fn upload(&self, secret: Option<&Secret>) -> std::result::Result<(), UploadError> {
        let secret = secret.ok_or_else(|| UploadError::Refused("no credential".into()))?;
        let dir = self
            .clone_into(&self.read_url(), "push")
            .map_err(UploadError::Refused)?;
        std::fs::write(dir.join("PKGBUILD"), &self.pkgbuild)
            .map_err(|e| UploadError::Refused(e.to_string()))?;
        std::fs::write(dir.join(".SRCINFO"), &self.srcinfo)
            .map_err(|e| UploadError::Refused(e.to_string()))?;
        let (name, email) = &self.author;
        let message = format!(
            "{} {}: packaging release {}",
            self.name, self.version, self.release
        );
        for args in [
            vec!["add", "PKGBUILD", ".SRCINFO"],
            vec![
                "-c",
                &format!("user.name={name}"),
                "-c",
                &format!("user.email={email}"),
                "-c",
                "commit.gpgsign=false",
                "commit",
                "--quiet",
                "-m",
                &message,
            ],
        ] {
            git(&dir, &self.work, &args, None).map_err(UploadError::Refused)?;
        }
        // The key as a file of the scratch directory (ssh wants a newline at the end and a private file), removed afterwards.
        let key = self.work.join("aur-key");
        write_private(&key, &format!("{}\n", secret.expose()))
            .map_err(|e| UploadError::Refused(e.to_string()))?;
        let ssh = format!(
            "ssh -i {} -o IdentitiesOnly=yes -o StrictHostKeyChecking=accept-new -o UserKnownHostsFile={} -o ConnectTimeout=20 -o ServerAliveInterval=15 -o ServerAliveCountMax=4 -o BatchMode=yes",
            key.display(),
            self.work.join("known_hosts").display()
        );
        let push_url = format!(
            "{}/{}.git",
            self.endpoints.aur_push.trim_end_matches('/'),
            self.name
        );
        let pushed = git(
            &dir,
            &self.work,
            &["push", "--quiet", &push_url, "HEAD:master"],
            Some(&ssh),
        );
        let _ = std::fs::remove_file(&key);
        // A push that failed after the remote took it is a state the next read shows: the outcome is unknown.
        pushed.map(|_| ()).map_err(UploadError::Unknown)
    }
}

fn write_private(path: &Path, text: &str) -> std::io::Result<()> {
    use std::io::Write;
    #[cfg(unix)]
    use std::os::unix::fs::OpenOptionsExt;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    options.mode(0o600);
    options.open(path)?.write_all(text.as_bytes())
}

#[cfg(test)]
pub mod tests {
    use super::super::fake::{answer, Routes};
    use super::*;
    use serde_json::json;

    fn srcinfo(name: &str, pkgver: &str, pkgrel: &str, canonical: &str) -> Vec<u8> {
        format!(
            "pkgbase = {name}\n\tpkgdesc = d\n\tpkgver = {pkgver}\n\tpkgrel = {pkgrel}\n\tsource = {name}::{canonical}#tag=v{pkgver}\n\npkgname = {name}\n"
        )
        .into_bytes()
    }

    fn run(dir: &Path, args: &[&str]) {
        let ok = Command::new("git")
            .current_dir(dir)
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.org")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.org")
            .output()
            .unwrap();
        assert!(
            ok.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&ok.stderr)
        );
    }

    /// A "remote" AUR: a bare repository per package in `root`, holding `files` on master.
    fn remote(root: &Path, name: &str, files: &[(&str, &[u8])]) {
        let bare = root.join(format!("{name}.git"));
        std::fs::create_dir_all(&bare).unwrap();
        run(
            &bare,
            &["init", "--quiet", "--bare", "--initial-branch=master"],
        );
        let seed = root.join(format!("seed-{name}"));
        std::fs::create_dir_all(&seed).unwrap();
        run(&seed, &["init", "--quiet", "--initial-branch=master"]);
        for (file, bytes) in files {
            std::fs::write(seed.join(file), bytes).unwrap();
        }
        run(&seed, &["add", "."]);
        run(&seed, &["commit", "--quiet", "-m", "seed"]);
        run(
            &seed,
            &["push", "--quiet", bare.to_str().unwrap(), "HEAD:master"],
        );
        // The unit pushes with a plain `git push`: it must be allowed to update a shallow clone's parent.
        run(&bare, &["config", "receive.shallowUpdate", "true"]);
    }

    fn destination(
        routes: &Arc<Routes>,
        root: &Path,
        work: &Path,
        pkgbuild: &[u8],
        info: Vec<u8>,
    ) -> Aur {
        Aur {
            http: routes.clone(),
            endpoints: Endpoints {
                aur_rpc: "https://aur.example/rpc/v5".into(),
                aur_read: format!("file://{}", root.display()),
                aur_push: format!("file://{}", root.display()),
                ..Endpoints::default()
            },
            name: "thing".into(),
            version: "1.2.0-1".into(),
            pkgbuild: pkgbuild.to_vec(),
            srcinfo: info,
            work: work.to_owned(),
            author: ("Release Bot".into(), "bot@example.org".into()),
            release: "v1.2.0 of team/thing".into(),
        }
    }

    fn rpc(routes: &Arc<Routes>, version: Option<&str>) {
        let body = match version {
            Some(v) => json!({"resultcount": 1, "results": [{"Version": v}]}),
            None => json!({"resultcount": 0, "results": []}),
        }
        .to_string();
        routes.on(move |r| {
            r.url
                .contains("/info?arg")
                .then(|| answer(200, body.clone()))
        });
    }

    #[test]
    fn the_recipe_is_checked_before_any_network() {
        let info = srcinfo("thing", "1.2.0", "1", "https://example.org/team/thing.git");
        check_recipe(
            "thing",
            "1.2.0-1",
            &info,
            Some("https://example.org/team/thing.git"),
            true,
        )
        .unwrap();
        for (version, canonical, tag, message) in [
            (
                "1.2.0-2",
                Some("https://example.org/team/thing.git"),
                true,
                "not 1.2.0-2",
            ),
            (
                "1.2.0-1",
                Some("https://elsewhere.example/x.git"),
                true,
                "not the canonical",
            ),
            ("1.2.0-1", None, true, "no canonical source"),
            (
                "1.2.0-1",
                Some("https://example.org/team/thing.git"),
                false,
                "does not have",
            ),
        ] {
            let error = check_recipe("thing", version, &info, canonical, tag)
                .unwrap_err()
                .to_string();
            assert!(error.contains(message), "{error}");
        }
    }

    #[test]
    fn versions_compare_as_numbers() {
        assert!(
            newer("1.10.0-1", "1.9.0-1")
                && newer("1.2.0-2", "1.2.0-1")
                && !newer("1.2.0-1", "1.2.0-1")
        );
    }

    #[test]
    fn identity_is_the_recipe_at_the_head_of_the_aur_repository() {
        let root = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let info = srcinfo("thing", "1.2.0", "1", "https://example.org/team/thing.git");
        remote(
            root.path(),
            "thing",
            &[("PKGBUILD", b"pkgname=thing\n"), (".SRCINFO", &info)],
        );
        let routes = Routes::new();
        rpc(&routes, Some("1.2.0-1"));
        let same = destination(
            &routes,
            root.path(),
            work.path(),
            b"pkgname=thing\n",
            info.clone(),
        );
        assert_eq!(same.observe().unwrap(), Observed::Same);
        let other = destination(
            &routes,
            root.path(),
            work.path(),
            b"pkgname=thing # edited\n",
            info.clone(),
        );
        assert!(matches!(other.observe().unwrap(), Observed::Different(_)));
        // Another version published: this one is to be uploaded; a newer one is never downgraded.
        let routes = Routes::new();
        rpc(&routes, Some("1.1.0-1"));
        assert_eq!(
            destination(&routes, root.path(), work.path(), b"x", info.clone())
                .observe()
                .unwrap(),
            Observed::VersionAbsent
        );
        let routes = Routes::new();
        rpc(&routes, Some("1.3.0-1"));
        assert!(
            matches!(destination(&routes, root.path(), work.path(), b"x", info.clone()).observe().unwrap(), Observed::Different(s) if s.contains("newer"))
        );
        let routes = Routes::new();
        rpc(&routes, None);
        assert_eq!(
            destination(&routes, root.path(), work.path(), b"x", info)
                .observe()
                .unwrap(),
            Observed::NameUnknown
        );
    }

    #[test]
    fn the_upload_commits_the_two_files_and_pushes_them_with_the_key_as_a_scratch_file() {
        let root = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let old = srcinfo("thing", "1.1.0", "1", "https://example.org/team/thing.git");
        remote(
            root.path(),
            "thing",
            &[("PKGBUILD", b"pkgname=thing\n# old\n"), (".SRCINFO", &old)],
        );
        let info = srcinfo("thing", "1.2.0", "1", "https://example.org/team/thing.git");
        let routes = Routes::new();
        let d = destination(
            &routes,
            root.path(),
            work.path(),
            b"pkgname=thing\n# new\n",
            info.clone(),
        );
        d.upload(Some(&Secret::new("-----KEY-----"))).unwrap();
        // The remote now holds the release's two files, committed as the declared author.
        let check = tempfile::tempdir().unwrap();
        run(
            check.path(),
            &[
                "clone",
                "--quiet",
                &format!("{}/thing.git", root.path().display()),
                "c",
            ],
        );
        assert_eq!(
            std::fs::read(check.path().join("c/PKGBUILD")).unwrap(),
            b"pkgname=thing\n# new\n"
        );
        assert_eq!(
            std::fs::read(check.path().join("c/.SRCINFO")).unwrap(),
            info
        );
        let log = git(
            &check.path().join("c"),
            check.path(),
            &["log", "-1", "--format=%an <%ae> %s"],
            None,
        )
        .unwrap();
        assert!(log.starts_with("Release Bot <bot@example.org> thing 1.2.0-1: packaging release v1.2.0 of team/thing"), "{log}");
        // The key file does not stay.
        assert!(!work.path().join("aur-key").exists());
    }
}
