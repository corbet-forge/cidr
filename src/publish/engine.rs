//! One destination, from "what does it hold" to a recorded outcome: the rules of RELEASE-RECIPE.md section 7.
//!
//! * **Identity, never "exists".** The destination is read before and after the upload and compared with the digest of the
//!   verified release record. The same bytes are complete; other bytes, a name the registry never saw, or an identity the
//!   registry cannot show are a STOP; an upload whose outcome is unknown is looked at again and never repeated on a guess.
//! * **The files are the release's.** Nothing is rebuilt or repackaged here: a destination uploads the asset it was given.
//! * **Pacing.** Admission per registry and credential (the ledger), a rejection delay honoured by every release, a bounded wait
//!   for the registry to serve what it took.
//! * **The credential** is read, from its file, only after the destination passed everything above and was admitted.
use super::journal::{Entry, Sink};
use super::ledger::Ledger;
use super::secret::{Credentials, Secret};
use crate::Result;
use std::time::Duration;

/// What a destination holds for the name and version of the release.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Observed {
    /// The registry has never seen the name: a first publish is the owner's.
    NameUnknown,
    /// The name exists; this version (or file) does not.
    VersionAbsent,
    /// It holds exactly the expected bytes.
    Same,
    /// It holds other bytes (the digest it shows).
    Different(String),
    /// It cannot show an identity (the reason).
    Unverifiable(String),
}

/// Why an upload did not go through.
#[derive(Debug)]
pub enum UploadError {
    /// The registry asks to be left alone for a while (seconds, when it says).
    RateLimited { retry_after: Option<u64> },
    /// The registry refused (nothing was applied).
    Refused(String),
    /// The outcome is unknown (a timeout or a reset after the request left).
    Unknown(String),
}

pub trait Destination: Send + Sync {
    /// `registry:name` (a file of a package for PyPI), the journal's key.
    fn id(&self) -> String;
    /// The registry, the pacing key's first half.
    fn registry(&self) -> &str;
    /// The credential file this destination reads when it uploads (the pacing key's second half); none for a read-only one.
    fn credential(&self) -> Option<&'static str>;
    fn name(&self) -> String;
    fn version(&self) -> String;
    /// The digest the release record gives (what the destination must hold).
    fn expected(&self) -> String;
    fn observe(&self) -> Result<Observed>;
    fn upload(&self, secret: Option<&Secret>) -> std::result::Result<(), UploadError>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Complete {
        observed: bool,
        digest: String,
    },
    Stopped(String),
    Deferred {
        not_before: u64,
        reason: String,
    },
    Failed(String),
    /// A dry run: what would be uploaded.
    Planned(String),
    /// The channel is declared and allowed and has no implementation here (a repair item, not a failure).
    Unsupported(String),
    /// Nothing to do for this release (a patch release for a package manager that needs every platform).
    Skipped(String),
}

impl Outcome {
    pub fn label(&self) -> &'static str {
        match self {
            Outcome::Complete { .. } => "complete",
            Outcome::Stopped(_) => "stopped",
            Outcome::Deferred { .. } => "deferred",
            Outcome::Failed(_) => "failed",
            Outcome::Planned(_) => "planned",
            Outcome::Unsupported(_) => "unsupported",
            Outcome::Skipped(_) => "skipped",
        }
    }
}

pub struct Env<'a> {
    pub creds: &'a Credentials,
    pub ledger: &'a Ledger,
    pub sink: &'a dyn Sink,
    pub dry_run: bool,
    /// The wait after an upload between two looks at the registry, and how many looks.
    pub visible_tries: u32,
    pub visible_delay: Duration,
    /// The pause between two uploads through one key.
    pub pace: Duration,
    /// How long a destination whose state could not be read waits before it is looked at again.
    pub retry_after: u64,
    pub now: &'a (dyn Fn() -> u64 + Sync),
    pub run: &'a str,
    pub context: &'a Context,
}

/// What every journal record of a release carries.
#[derive(Debug, Clone)]
pub struct Context {
    pub repository: String,
    pub tag: String,
    pub commit: String,
}

fn entry(
    d: &dyn Destination,
    env: &Env<'_>,
    outcome: &Outcome,
    observed: Option<String>,
    uploaded: bool,
) -> Entry {
    let (detail, not_before) = match outcome {
        Outcome::Stopped(m)
        | Outcome::Failed(m)
        | Outcome::Planned(m)
        | Outcome::Unsupported(m)
        | Outcome::Skipped(m) => (m.clone(), None),
        Outcome::Deferred { not_before, reason } => (reason.clone(), Some(*not_before)),
        Outcome::Complete { .. } => (String::new(), None),
    };
    Entry {
        repository: env.context.repository.clone(),
        tag: env.context.tag.clone(),
        commit: env.context.commit.clone(),
        destination: d.id(),
        registry: d.registry().to_owned(),
        name: d.name(),
        version: d.version(),
        expected: d.expected(),
        observed,
        outcome: outcome.label().to_owned(),
        detail,
        not_before,
        uploaded,
        run: env.run.to_owned(),
        time: (env.now)(),
    }
}

/// Record an outcome. A journal that cannot be written turns a good outcome into a failure: a publication nobody can see is
/// not a publication.
fn record(
    d: &dyn Destination,
    env: &Env<'_>,
    outcome: Outcome,
    observed: Option<String>,
    uploaded: bool,
) -> Outcome {
    // A dry run posts nothing: the outcome is reported, no journal file of the forge, the host or the owner is written.
    if env.dry_run {
        return outcome;
    }
    let written = match &outcome {
        Outcome::Complete { observed: true, .. } => env
            .sink
            .complete(&entry(d, env, &outcome, observed, uploaded)),
        Outcome::Complete { .. } => {
            let record = entry(d, env, &outcome, observed, uploaded);
            env.sink
                .attempt(&record)
                .and_then(|()| env.sink.complete(&record))
        }
        Outcome::Planned(_) => Ok(()),
        _ => env
            .sink
            .attempt(&entry(d, env, &outcome, observed, uploaded)),
    };
    match written {
        Ok(()) => outcome,
        Err(error) => Outcome::Failed(format!(
            "{} ({}): the journal could not be written: {error}",
            d.id(),
            outcome.label()
        )),
    }
}

fn digest_of(observed: &Observed) -> Option<String> {
    match observed {
        Observed::Different(found) => Some(found.clone()),
        _ => None,
    }
}

/// Publish one destination.
pub fn publish(d: &dyn Destination, env: &Env<'_>) -> Outcome {
    let before = match d.observe() {
        Ok(observed) => observed,
        Err(error) => {
            // The destination could not be read: never upload on a guess.
            let not_before = (env.now)() + env.retry_after;
            return record(
                d,
                env,
                Outcome::Deferred {
                    not_before,
                    reason: format!("cannot read what {} holds: {error}", d.id()),
                },
                None,
                false,
            );
        }
    };
    match &before {
        Observed::Same => {
            return record(
                d,
                env,
                Outcome::Complete {
                    observed: true,
                    digest: d.expected(),
                },
                Some(d.expected()),
                false,
            )
        }
        Observed::Different(found) => {
            return record(
                d,
                env,
                Outcome::Stopped(format!(
                    "{} already holds {}, not the release's {}: the version is burnt there and a new version is the answer",
                    d.id(),
                    found,
                    d.expected()
                )),
                digest_of(&before),
                false,
            )
        }
        Observed::Unverifiable(why) => {
            return record(
                d,
                env,
                Outcome::Stopped(format!(
                    "{} cannot show what it holds ({why}): nothing is uploaded on a guess",
                    d.id()
                )),
                None,
                false,
            )
        }
        Observed::NameUnknown => {
            return record(
                d,
                env,
                Outcome::Stopped(format!(
                    "{} has never published {}: a first publish is the owner's decision, not this flow's",
                    d.registry(),
                    d.name()
                )),
                None,
                false,
            )
        }
        Observed::VersionAbsent => {}
    }
    if env.dry_run {
        return record(
            d,
            env,
            Outcome::Planned(format!("would upload {} ({})", d.id(), d.expected())),
            None,
            false,
        );
    }
    let key = match d.credential() {
        Some(credential) => format!("{}.{}", d.registry(), credential),
        None => d.registry().to_owned(),
    };
    let guard = match env.ledger.admit(&key, env.pace, env.now) {
        Ok(Ok(guard)) => guard,
        Ok(Err(wait)) => {
            return record(
                d,
                env,
                Outcome::Deferred {
                    not_before: wait.not_before,
                    reason: format!(
                        "{} asked to be left alone until {}",
                        d.registry(),
                        wait.not_before
                    ),
                },
                None,
                false,
            )
        }
        Err(error) => {
            return record(
                d,
                env,
                Outcome::Failed(format!("the pacing ledger: {error}")),
                None,
                false,
            )
        }
    };
    let secret = match d.credential().map(|name| env.creds.read(name)).transpose() {
        Ok(secret) => secret,
        Err(error) => return record(d, env, Outcome::Failed(error.to_string()), None, false),
    };
    let uploaded = d.upload(secret.as_ref());
    drop(secret);
    let at = (env.now)();
    match uploaded {
        Ok(()) => {
            if let Err(error) = guard.finished(at) {
                return record(
                    d,
                    env,
                    Outcome::Failed(format!("the pacing ledger: {error}")),
                    None,
                    true,
                );
            }
        }
        Err(UploadError::RateLimited { retry_after }) => {
            let not_before = at + retry_after.unwrap_or(3600);
            if let Err(error) = guard.rejected(at, not_before) {
                return record(
                    d,
                    env,
                    Outcome::Failed(format!("the pacing ledger: {error}")),
                    None,
                    false,
                );
            }
            return record(
                d,
                env,
                Outcome::Deferred {
                    not_before,
                    reason: format!("{} rejected the upload for now (rate limit)", d.registry()),
                },
                None,
                false,
            );
        }
        Err(UploadError::Refused(why)) => {
            let _ = guard.finished(at);
            return record(
                d,
                env,
                Outcome::Failed(format!("{} refused the upload: {why}", d.registry())),
                None,
                false,
            );
        }
        Err(UploadError::Unknown(why)) => {
            // Applied or not, nobody knows: look, and never upload a second time on a guess.
            let _ = guard.finished(at);
            return after_unknown(d, env, &why);
        }
    }
    look_again(d, env, true, "the registry does not serve it yet")
}

/// After an upload, the registry is read until it shows the bytes (bounded). Same: complete. Other: stop. Not yet: deferred.
fn look_again(d: &dyn Destination, env: &Env<'_>, uploaded: bool, pending: &str) -> Outcome {
    let mut last = pending.to_owned();
    for attempt in 0..env.visible_tries.max(1) {
        if attempt > 0 {
            std::thread::sleep(env.visible_delay);
        }
        match d.observe() {
            Ok(Observed::Same) => {
                return record(
                    d,
                    env,
                    Outcome::Complete {
                        observed: false,
                        digest: d.expected(),
                    },
                    Some(d.expected()),
                    uploaded,
                )
            }
            Ok(Observed::Different(found)) => {
                return record(
                    d,
                    env,
                    Outcome::Stopped(format!(
                        "{} serves {found} after the upload, not the release's {}",
                        d.id(),
                        d.expected()
                    )),
                    Some(found),
                    uploaded,
                )
            }
            Ok(Observed::Unverifiable(why)) => {
                return record(
                    d,
                    env,
                    Outcome::Stopped(format!(
                        "after the upload {} cannot show what it holds ({why})",
                        d.id()
                    )),
                    None,
                    uploaded,
                )
            }
            Ok(Observed::VersionAbsent | Observed::NameUnknown) => last = pending.to_owned(),
            Err(error) => last = format!("cannot read the destination: {error}"),
        }
    }
    record(
        d,
        env,
        Outcome::Deferred {
            not_before: (env.now)() + env.retry_after,
            reason: format!(
                "{}: {last}; a later run reads it again and uploads nothing a second time",
                d.id()
            ),
        },
        None,
        uploaded,
    )
}

fn after_unknown(d: &dyn Destination, env: &Env<'_>, why: &str) -> Outcome {
    look_again(
        d,
        env,
        true,
        &format!("the outcome of the upload is unknown ({why})"),
    )
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::publish::journal::Memory;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;

    /// A destination that behaves as scripted: the answers of `observe` in order (the last repeats) and of `upload`.
    pub struct Fake {
        pub observed: Mutex<Vec<std::result::Result<Observed, String>>>,
        pub upload: Mutex<Option<std::result::Result<(), UploadErrorKind>>>,
        pub uploads: AtomicUsize,
        pub reads: AtomicUsize,
        pub credential: Option<&'static str>,
    }

    pub enum UploadErrorKind {
        Rate(Option<u64>),
        Refused(&'static str),
        Unknown(&'static str),
    }

    impl Fake {
        pub fn new(
            observed: Vec<std::result::Result<Observed, String>>,
            upload: std::result::Result<(), UploadErrorKind>,
        ) -> Fake {
            Fake {
                observed: Mutex::new(observed),
                upload: Mutex::new(Some(upload)),
                uploads: AtomicUsize::new(0),
                reads: AtomicUsize::new(0),
                credential: Some("fake-token"),
            }
        }
    }

    impl Destination for Fake {
        fn id(&self) -> String {
            "fake:thing".into()
        }
        fn registry(&self) -> &str {
            "fake"
        }
        fn credential(&self) -> Option<&'static str> {
            self.credential
        }
        fn name(&self) -> String {
            "thing".into()
        }
        fn version(&self) -> String {
            "1.0.0".into()
        }
        fn expected(&self) -> String {
            "sha256:aa".into()
        }
        fn observe(&self) -> Result<Observed> {
            self.reads.fetch_add(1, Ordering::SeqCst);
            let mut list = self.observed.lock().unwrap();
            let next = if list.len() > 1 {
                list.remove(0)
            } else {
                list[0].clone()
            };
            next.map_err(crate::Error::Failed)
        }
        fn upload(&self, secret: Option<&Secret>) -> std::result::Result<(), UploadError> {
            self.uploads.fetch_add(1, Ordering::SeqCst);
            assert_eq!(
                secret.map(Secret::expose),
                self.credential.map(|_| "tok"),
                "the credential file's value"
            );
            match self.upload.lock().unwrap().take().expect("uploaded twice") {
                Ok(()) => Ok(()),
                Err(UploadErrorKind::Rate(after)) => {
                    Err(UploadError::RateLimited { retry_after: after })
                }
                Err(UploadErrorKind::Refused(m)) => Err(UploadError::Refused(m.into())),
                Err(UploadErrorKind::Unknown(m)) => Err(UploadError::Unknown(m.into())),
            }
        }
    }

    struct Rig {
        dir: tempfile::TempDir,
        sink: Memory,
        context: Context,
        creds_dir: tempfile::TempDir,
    }

    impl Rig {
        fn new() -> Rig {
            let creds_dir = tempfile::tempdir().unwrap();
            std::fs::write(creds_dir.path().join("fake-token"), "tok\n").unwrap();
            Rig {
                dir: tempfile::tempdir().unwrap(),
                sink: Memory::default(),
                context: Context {
                    repository: "o/r".into(),
                    tag: "v1.0.0".into(),
                    commit: "a".repeat(40),
                },
                creds_dir,
            }
        }

        fn run(&self, d: &dyn Destination, dry: bool) -> Outcome {
            let creds = Credentials::in_dir(self.creds_dir.path());
            let ledger = Ledger::new(self.dir.path()).unwrap();
            let now = || 1_000u64;
            let env = Env {
                creds: &creds,
                ledger: &ledger,
                sink: &self.sink,
                dry_run: dry,
                visible_tries: 3,
                visible_delay: Duration::ZERO,
                pace: Duration::ZERO,
                retry_after: 300,
                now: &now,
                run: "run1",
                context: &self.context,
            };
            publish(d, &env)
        }
    }

    use Observed::*;

    #[test]
    fn nothing_there_is_uploaded_and_read_back_and_journaled() {
        let rig = Rig::new();
        let d = Fake::new(vec![Ok(VersionAbsent), Ok(Same)], Ok(()));
        let outcome = rig.run(&d, false);
        assert_eq!(
            outcome,
            Outcome::Complete {
                observed: false,
                digest: "sha256:aa".into()
            }
        );
        assert_eq!(d.uploads.load(Ordering::SeqCst), 1);
        let attempts = rig.sink.attempts.lock().unwrap();
        assert_eq!(
            (
                attempts.len(),
                attempts[0].outcome.as_str(),
                attempts[0].uploaded
            ),
            (1, "complete", true)
        );
        assert_eq!(rig.sink.completes.lock().unwrap().len(), 1);
        // The pacing ledger recorded the upload.
        let ledger = Ledger::new(rig.dir.path()).unwrap();
        assert_eq!(ledger.state("fake.fake-token").unwrap().attempts, 1);
    }

    #[test]
    fn the_same_bytes_are_complete_and_a_second_start_uploads_and_changes_nothing() {
        let rig = Rig::new();
        let d = Fake::new(vec![Ok(Same)], Ok(()));
        let outcome = rig.run(&d, false);
        assert_eq!(
            outcome,
            Outcome::Complete {
                observed: true,
                digest: "sha256:aa".into()
            }
        );
        assert_eq!(d.uploads.load(Ordering::SeqCst), 0);
        // Only the fixed-bytes completion record; no attempt entry.
        assert!(rig.sink.attempts.lock().unwrap().is_empty());
        assert_eq!(rig.sink.completes.lock().unwrap().len(), 1);
        // The credential file was never read: the file is not even needed.
        std::fs::remove_file(rig.creds_dir.path().join("fake-token")).unwrap();
        assert!(matches!(rig.run(&d, false), Outcome::Complete { .. }));
    }

    #[test]
    fn other_bytes_an_unseen_name_and_an_unreadable_identity_stop_and_upload_nothing() {
        for (observed, message) in [
            (Ok(Different("sha256:bb".into())), "already holds sha256:bb"),
            (
                Ok(Unverifiable("no digest".into())),
                "cannot show what it holds (no digest)",
            ),
            (Ok(NameUnknown), "first publish is the owner's"),
        ] {
            let rig = Rig::new();
            let d = Fake::new(vec![observed], Ok(()));
            match rig.run(&d, false) {
                Outcome::Stopped(text) => assert!(text.contains(message), "{text}"),
                other => panic!("{other:?}"),
            }
            assert_eq!(d.uploads.load(Ordering::SeqCst), 0);
            assert_eq!(rig.sink.attempts.lock().unwrap()[0].outcome, "stopped");
        }
    }

    #[test]
    fn a_destination_that_cannot_be_read_is_deferred_never_uploaded_to() {
        let rig = Rig::new();
        let d = Fake::new(vec![Err("timeout".into())], Ok(()));
        match rig.run(&d, false) {
            Outcome::Deferred { not_before, reason } => {
                assert_eq!(not_before, 1_300);
                assert!(reason.contains("timeout"));
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(d.uploads.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn a_rate_limit_is_kept_for_every_release_and_nothing_is_tried_before_it_ends() {
        let rig = Rig::new();
        let d = Fake::new(
            vec![Ok(VersionAbsent)],
            Err(UploadErrorKind::Rate(Some(120))),
        );
        assert_eq!(
            rig.run(&d, false),
            Outcome::Deferred {
                not_before: 1_120,
                reason: "fake rejected the upload for now (rate limit)".into()
            }
        );
        // The next release reads the persisted delay and does not even try.
        let second = Fake::new(vec![Ok(VersionAbsent)], Ok(()));
        match rig.run(&second, false) {
            Outcome::Deferred { not_before, .. } => assert_eq!(not_before, 1_120),
            other => panic!("{other:?}"),
        }
        assert_eq!(second.uploads.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn an_upload_of_unknown_outcome_is_looked_at_never_repeated() {
        // It had been applied: complete.
        let rig = Rig::new();
        let d = Fake::new(
            vec![Ok(VersionAbsent), Ok(Same)],
            Err(UploadErrorKind::Unknown("reset")),
        );
        assert!(matches!(
            rig.run(&d, false),
            Outcome::Complete {
                observed: false,
                ..
            }
        ));
        assert_eq!(d.uploads.load(Ordering::SeqCst), 1);
        // It had not: deferred, and a second upload is not made in this run.
        let rig = Rig::new();
        let d = Fake::new(
            vec![Ok(VersionAbsent)],
            Err(UploadErrorKind::Unknown("timeout")),
        );
        match rig.run(&d, false) {
            Outcome::Deferred { reason, .. } => assert!(
                reason.contains("unknown (timeout)") && reason.contains("nothing a second time"),
                "{reason}"
            ),
            other => panic!("{other:?}"),
        }
        assert_eq!(d.uploads.load(Ordering::SeqCst), 1);
        // Other bytes appear: stop.
        let rig = Rig::new();
        let d = Fake::new(
            vec![Ok(VersionAbsent), Ok(Different("sha256:cc".into()))],
            Err(UploadErrorKind::Unknown("reset")),
        );
        assert!(matches!(rig.run(&d, false), Outcome::Stopped(_)));
    }

    #[test]
    fn a_refused_upload_fails_and_a_dry_run_reads_and_plans_only() {
        let rig = Rig::new();
        let d = Fake::new(
            vec![Ok(VersionAbsent)],
            Err(UploadErrorKind::Refused("bad metadata")),
        );
        match rig.run(&d, false) {
            Outcome::Failed(text) => assert!(text.contains("bad metadata")),
            other => panic!("{other:?}"),
        }
        let rig = Rig::new();
        let d = Fake::new(vec![Ok(VersionAbsent)], Ok(()));
        std::fs::remove_file(rig.creds_dir.path().join("fake-token")).unwrap();
        assert!(matches!(rig.run(&d, true), Outcome::Planned(_)));
        assert_eq!(d.uploads.load(Ordering::SeqCst), 0);
        assert!(rig.sink.attempts.lock().unwrap().is_empty());
    }

    #[test]
    fn a_missing_credential_file_is_a_failure_before_any_upload() {
        let rig = Rig::new();
        std::fs::remove_file(rig.creds_dir.path().join("fake-token")).unwrap();
        let d = Fake::new(vec![Ok(VersionAbsent)], Ok(()));
        match rig.run(&d, false) {
            Outcome::Failed(text) => assert!(text.contains("fake-token")),
            other => panic!("{other:?}"),
        }
        assert_eq!(d.uploads.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn a_registry_that_has_not_served_the_upload_after_the_looks_is_deferred() {
        let rig = Rig::new();
        let d = Fake::new(vec![Ok(VersionAbsent)], Ok(()));
        match rig.run(&d, false) {
            Outcome::Deferred { reason, .. } => assert!(reason.contains("does not serve it yet")),
            other => panic!("{other:?}"),
        }
        assert_eq!(d.reads.load(Ordering::SeqCst), 1 + 3);
    }
}
