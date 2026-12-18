//! The output directory of `cidr worker build`: the spool layout the delivery tool reads.
//!
//! A build unit without any credential builds into a directory only it can write; the delivery unit reads that
//! directory and never writes there (`cidd`'s `spool` source). The directory holds exactly `bundle.tar.gz`,
//! `release.json` and `SHA256SUMS` for one commit and program, and the delivery tool refuses a file that is a symlink,
//! has more than one link, is not a regular file, or can be written by group or others. This module writes the three
//! files so that none of that can be the writer's doing:
//!
//! * a directory that is a symlink, or a path that is not a directory, is refused; a directory that does not exist is
//!   created with mode `0755` (the caller's umask does not decide it: the delivery account has to read it);
//! * the three names are removed first (a link is removed, never followed), so no earlier build's file, link or
//!   hard link can be written through and the three are never a mix of two builds;
//! * every file is created new (`O_EXCL`, which does not follow a link), with mode `0644` whatever the umask says,
//!   one link, regular, and `SHA256SUMS` is written last: a build that stopped half way leaves no sums, which
//!   `cidd` refuses.
//!
//! The directory's own mode and owner are the caller's: `cidd` refuses a spool that others can write.

use std::fs;
use std::io::Write;
use std::path::Path;

use crate::{Error, Result};

/// The mode of every file of the spool: readable by the delivery account, writable by the build account only.
pub const FILE_MODE: u32 = 0o644;
/// The mode of a spool directory this module creates.
pub const DIR_MODE: u32 = 0o755;

/// The three files, in the order they are written; the sums come last.
pub const FILES: [&str; 3] = ["bundle.tar.gz", "release.json", "SHA256SUMS"];

/// Write the release into `out`.
pub fn write(out: &Path, bundle: &[u8], release_json: &[u8], sums: &[u8]) -> Result<()> {
    prepare(out)?;
    for name in FILES.iter().rev() {
        remove(&out.join(name))?;
    }
    for (name, bytes) in FILES.iter().zip([bundle, release_json, sums]) {
        create(&out.join(name), bytes)?;
    }
    Ok(())
}

fn prepare(out: &Path) -> Result<()> {
    match fs::symlink_metadata(out) {
        Ok(meta) if meta.file_type().is_symlink() => Err(Error::Refused(format!(
            "the output directory {} is a symlink: give the real path",
            out.display()
        ))),
        Ok(meta) if !meta.is_dir() => Err(Error::Refused(format!(
            "the output path {} exists and is not a directory",
            out.display()
        ))),
        Ok(_) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            if let Some(parent) = out.parent().filter(|parent| !parent.as_os_str().is_empty()) {
                fs::create_dir_all(parent)?;
            }
            modes::create_dir(out)?;
            Ok(())
        }
        Err(error) => Err(error.into()),
    }
}

/// The modes are a Unix matter: the delivery tool reads a spool on a Unix host. Elsewhere the files are created new and
/// nothing more is claimed.
#[cfg(unix)]
mod modes {
    use super::{DIR_MODE, FILE_MODE};
    use std::fs::{self, DirBuilder, File, OpenOptions};
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
    use std::path::Path;

    pub fn create_dir(out: &Path) -> std::io::Result<()> {
        DirBuilder::new().mode(DIR_MODE).create(out)?;
        // The umask may have removed bits the delivery account needs.
        fs::set_permissions(out, fs::Permissions::from_mode(DIR_MODE))
    }

    pub fn create_file(path: &Path) -> std::io::Result<File> {
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(FILE_MODE)
            .open(path)?;
        // The umask only removes bits: make the mode what the delivery account needs.
        file.set_permissions(fs::Permissions::from_mode(FILE_MODE))?;
        Ok(file)
    }
}

#[cfg(not(unix))]
mod modes {
    use std::fs::{DirBuilder, File, OpenOptions};
    use std::path::Path;

    pub fn create_dir(out: &Path) -> std::io::Result<()> {
        DirBuilder::new().create(out)
    }

    pub fn create_file(path: &Path) -> std::io::Result<File> {
        OpenOptions::new().write(true).create_new(true).open(path)
    }
}

/// Remove what is at `path' (a link itself, never its target); a directory there is refused.
fn remove(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => Err(Error::Refused(format!(
            "{} is a directory: the spool holds files only",
            path.display()
        ))),
        Ok(_) => Ok(fs::remove_file(path)?),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

fn create(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut file = modes::create_file(path)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::MetadataExt;

    fn put(out: &Path) -> Result<()> {
        write(out, b"bundle", b"{}\n", b"sums\n")
    }

    #[test]
    fn writes_three_regular_single_link_files_that_nobody_else_can_write() {
        let tmp = tempfile::tempdir().unwrap();
        let out = tmp.path().join("nested/out");
        put(&out).unwrap();
        assert_eq!(fs::metadata(&out).unwrap().mode() & 0o7777, DIR_MODE);
        for name in FILES {
            let meta = fs::symlink_metadata(out.join(name)).unwrap();
            assert!(meta.is_file(), "{name}");
            assert_eq!(meta.nlink(), 1, "{name}");
            assert_eq!(meta.mode() & 0o7777, FILE_MODE, "{name}");
        }
        assert_eq!(fs::read(out.join("SHA256SUMS")).unwrap(), b"sums\n");
    }

    #[test]
    fn a_strict_umask_does_not_hide_the_files_from_the_delivery_account() {
        // The umask only removes bits: whatever the process's, the modes are fixed. Set it strict, write, and look.
        let tmp = tempfile::tempdir().unwrap();
        // SAFETY: umask only changes this process's creation mask; the test restores it. The modes of the files
        // under test are set explicitly, so a test that runs beside this one is not affected.
        let old = unsafe { libc_umask(0o077) };
        let result = put(&tmp.path().join("out"));
        unsafe { libc_umask(old) };
        result.unwrap();
        for name in FILES {
            let mode = fs::metadata(tmp.path().join("out").join(name))
                .unwrap()
                .mode();
            assert_eq!(mode & 0o7777, FILE_MODE, "{name}");
        }
        assert_eq!(
            fs::metadata(tmp.path().join("out")).unwrap().mode() & 0o7777,
            DIR_MODE
        );
    }

    #[test]
    fn a_link_in_a_name_is_removed_and_never_written_through() {
        let tmp = tempfile::tempdir().unwrap();
        let out = tmp.path().join("out");
        fs::create_dir(&out).unwrap();
        let victim = tmp.path().join("victim");
        fs::write(&victim, "keep").unwrap();
        std::os::unix::fs::symlink(&victim, out.join("release.json")).unwrap();
        fs::hard_link(&victim, out.join("bundle.tar.gz")).unwrap();
        put(&out).unwrap();
        assert_eq!(
            fs::read(&victim).unwrap(),
            b"keep",
            "nothing was written through"
        );
        for name in FILES {
            let meta = fs::symlink_metadata(out.join(name)).unwrap();
            assert!(meta.is_file() && meta.nlink() == 1, "{name}");
        }
    }

    #[test]
    fn a_symlink_as_the_directory_and_a_directory_as_a_file_are_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let real = tmp.path().join("real");
        fs::create_dir(&real).unwrap();
        let link = tmp.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert!(put(&link).unwrap_err().to_string().contains("symlink"));
        assert!(fs::read_dir(&real).unwrap().next().is_none());

        let file = tmp.path().join("file");
        fs::write(&file, "x").unwrap();
        assert!(put(&file)
            .unwrap_err()
            .to_string()
            .contains("not a directory"));

        fs::create_dir(real.join("release.json")).unwrap();
        assert!(put(&real)
            .unwrap_err()
            .to_string()
            .contains("is a directory"));
    }

    #[test]
    fn the_sums_are_written_last_and_removed_first() {
        // An earlier build's sums must not survive next to a half-written new build.
        let tmp = tempfile::tempdir().unwrap();
        let out = tmp.path().join("out");
        put(&out).unwrap();
        // Make the second write fail on release.json (a directory there) after the old sums were removed.
        fs::remove_file(out.join("release.json")).unwrap();
        fs::create_dir(out.join("release.json")).unwrap();
        assert!(put(&out).is_err());
        assert!(
            fs::symlink_metadata(out.join("SHA256SUMS")).is_err(),
            "no sums are left to vouch for a half build"
        );
    }

    extern "C" {
        #[link_name = "umask"]
        fn libc_umask(mask: u32) -> u32;
    }
}
