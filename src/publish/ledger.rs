//! Pacing across releases: admission per registry and credential.
//!
//! The publisher runs on one host, so the ledger is a directory of that host's: per key (`<registry>.<credential>`) one lock
//! file and one state file. A destination holds the key's lock for the length of its own upload only, so two releases of one
//! registry take turns and two registries never wait for each other. The state file keeps the end of the last upload (the next
//! one waits `pace` after it) and a `not_before` the registry's own rejection set: nobody tries before it, in any release. It
//! is persisted, so a restart resumes from it.
use crate::{Error, Result};
use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions};
use std::path::{Path, PathBuf};
use std::time::Duration;

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct State {
    /// Unix seconds before which the registry asked to be left alone.
    pub not_before: u64,
    /// Unix seconds the last upload through this key ended.
    pub last_finished: u64,
    /// Uploads made through this key, ever.
    pub attempts: u64,
}

pub struct Ledger {
    dir: PathBuf,
}

/// Admission to one key: the lock is held until the guard is dropped.
pub struct Guard {
    _lock: File,
    state_path: PathBuf,
    state: State,
}

/// The key is asked to wait: not before this Unix second.
#[derive(Debug, PartialEq, Eq)]
pub struct NotYet {
    pub not_before: u64,
}

fn io(path: &Path, error: std::io::Error) -> Error {
    Error::Failed(format!("{}: {error}", path.display()))
}

impl Ledger {
    pub fn new(dir: &Path) -> Result<Ledger> {
        fs::create_dir_all(dir).map_err(|error| io(dir, error))?;
        Ok(Ledger {
            dir: dir.to_owned(),
        })
    }

    fn path(&self, key: &str, extension: &str) -> Result<PathBuf> {
        if key.is_empty()
            || !key
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        {
            return Err(Error::Refused(format!("{key:?} is not a ledger key")));
        }
        Ok(self.dir.join(format!("{key}.{extension}")))
    }

    /// The state of a key (nothing is locked).
    pub fn state(&self, key: &str) -> Result<State> {
        let path = self.path(key, "json")?;
        match fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|error| {
                Error::Failed(format!("{} is not a ledger state: {error}", path.display()))
            }),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(State::default()),
            Err(error) => Err(io(&path, error)),
        }
    }

    /// Take the key's turn: wait for the lock, then refuse (`NotYet`) while the registry's rejection delay runs, else wait
    /// out `pace` since the last upload through the key (the lock stays held while it waits) and return the guard.
    pub fn admit(
        &self,
        key: &str,
        pace: Duration,
        now: &dyn Fn() -> u64,
    ) -> Result<std::result::Result<Guard, NotYet>> {
        let lock_path = self.path(key, "lock")?;
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&lock_path)
            .map_err(|error| io(&lock_path, error))?;
        lock.lock().map_err(|error| io(&lock_path, error))?;
        let state = self.state(key)?;
        if now() < state.not_before {
            return Ok(Err(NotYet {
                not_before: state.not_before,
            }));
        }
        let ready = state.last_finished.saturating_add(pace.as_secs());
        let current = now();
        if state.attempts > 0 && current < ready {
            std::thread::sleep(Duration::from_secs(ready - current));
        }
        Ok(Ok(Guard {
            _lock: lock,
            state_path: self.path(key, "json")?,
            state,
        }))
    }
}

impl Guard {
    fn save(&self) -> Result<()> {
        let tmp = self.state_path.with_extension("tmp");
        fs::write(&tmp, serde_json::to_vec_pretty(&self.state)?)
            .map_err(|error| io(&tmp, error))?;
        fs::rename(&tmp, &self.state_path).map_err(|error| io(&self.state_path, error))
    }

    /// An upload went through this key (applied or not): the next waits `pace` after `at`.
    pub fn finished(mut self, at: u64) -> Result<()> {
        self.state.last_finished = at;
        self.state.attempts += 1;
        self.save()
    }

    /// The registry rejected the upload and asked to be left alone until `not_before`.
    pub fn rejected(mut self, at: u64, not_before: u64) -> Result<()> {
        self.state.last_finished = at;
        self.state.attempts += 1;
        self.state.not_before = not_before;
        self.save()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn clock(start: u64) -> (std::sync::Arc<AtomicU64>, impl Fn() -> u64) {
        let time = std::sync::Arc::new(AtomicU64::new(start));
        let reader = time.clone();
        (time, move || reader.load(Ordering::SeqCst))
    }

    #[test]
    fn a_rejection_delay_is_kept_for_every_release_and_across_restarts() {
        let dir = tempfile::tempdir().unwrap();
        let (_, now) = clock(1_000);
        let ledger = Ledger::new(dir.path()).unwrap();
        let guard = ledger
            .admit("pypi.pypi", Duration::ZERO, &now)
            .unwrap()
            .ok()
            .unwrap();
        guard.rejected(1_000, 4_600).unwrap();
        // Another release, a new process: the same ledger directory says wait.
        let again = Ledger::new(dir.path()).unwrap();
        assert_eq!(
            again
                .admit("pypi.pypi", Duration::ZERO, &now)
                .unwrap()
                .err(),
            Some(NotYet { not_before: 4_600 })
        );
        // Another registry is not held back.
        assert!(again
            .admit("crates.crates-io", Duration::ZERO, &now)
            .unwrap()
            .is_ok());
        // After the delay the key is open again.
        let (_, later) = clock(4_600);
        assert!(again
            .admit("pypi.pypi", Duration::ZERO, &later)
            .unwrap()
            .is_ok());
        assert_eq!(again.state("pypi.pypi").unwrap().attempts, 1);
    }

    #[test]
    fn two_destinations_of_one_key_take_turns_and_two_keys_do_not_wait_for_each_other() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = std::sync::Arc::new(Ledger::new(dir.path()).unwrap());
        let order = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let now = || 10u64;
        let first = ledger
            .admit("npm.npm", Duration::ZERO, &now)
            .unwrap()
            .ok()
            .unwrap();
        let other = {
            let (ledger, order) = (ledger.clone(), order.clone());
            std::thread::spawn(move || {
                let guard = ledger
                    .admit("npm.npm", Duration::ZERO, &|| 10)
                    .unwrap()
                    .ok()
                    .unwrap();
                order.lock().unwrap().push("second");
                guard.finished(10).unwrap();
            })
        };
        // A different key is admitted while the first key is held.
        let free = ledger
            .admit("crates.crates-io", Duration::ZERO, &now)
            .unwrap()
            .ok()
            .unwrap();
        free.finished(10).unwrap();
        std::thread::sleep(Duration::from_millis(100));
        order.lock().unwrap().push("first");
        first.finished(10).unwrap();
        other.join().unwrap();
        assert_eq!(*order.lock().unwrap(), vec!["first", "second"]);
    }

    #[test]
    fn a_key_is_a_plain_name() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = Ledger::new(dir.path()).unwrap();
        for bad in ["", "../x", "a/b", "a b"] {
            assert!(ledger.state(bad).is_err(), "{bad}");
        }
    }
}
