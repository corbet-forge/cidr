//! A released file never holds a path of the machine that built it: `release build` reads every finished file, and
//! the members of the archives among them, and refuses one that names the workspace, `CARGO_HOME`, `RUSTUP_HOME` or
//! the home folder. A public file names no machine, and a build elsewhere can only equal a file that holds none.
//! There is no switch: the repair is in the build (`--remap-path-prefix`, `-ffile-prefix-map`, `-trimpath`).

use crate::Error;
use crate::Result;
use std::{
    collections::BTreeMap,
    ffi::OsString,
    fs,
    io::{self, Cursor, Read},
    path::{Path, PathBuf},
};

/// How deep an archive inside an archive is opened; anything deeper is read as plain bytes.
const DEPTH: usize = 4;
const CHUNK: usize = 1 << 16;

/// The paths a build of this machine can leave in a file, longest first, each with the words the refusal uses.
pub(crate) struct Needles(Vec<(Vec<u8>, &'static str)>);

impl Needles {
    pub(crate) fn new(workspace: &Path, variable: impl Fn(&str) -> Option<OsString>) -> Needles {
        let set = |name: &str| {
            variable(name)
                .filter(|value| !value.is_empty())
                .map(PathBuf::from)
        };
        let home = set("HOME");
        let under_home = |name: &str| home.as_ref().map(|home| home.join(name));
        let places = [
            (Some(workspace.to_path_buf()), "workspace"),
            (
                set("CARGO_HOME").or_else(|| under_home(".cargo")),
                "CARGO_HOME",
            ),
            (
                set("RUSTUP_HOME").or_else(|| under_home(".rustup")),
                "RUSTUP_HOME",
            ),
            (home.clone(), "home folder"),
        ];
        let mut needles: Vec<(Vec<u8>, &'static str)> = Vec::new();
        for (path, kind) in places {
            let Some(path) = path else { continue };
            // As named, and as the file system resolves it: a compiler may write either.
            for path in [fs::canonicalize(&path).ok(), Some(path)]
                .into_iter()
                .flatten()
            {
                let mut bytes = path.to_string_lossy().into_owned().into_bytes();
                while bytes.last() == Some(&b'/') {
                    bytes.pop();
                }
                // `/` or an empty or relative value names no machine and would match everything.
                if bytes.len() > 1
                    && path.is_absolute()
                    && !needles.iter().any(|(have, _)| *have == bytes)
                {
                    needles.push((bytes, kind));
                }
            }
        }
        needles.sort_by_key(|(bytes, _)| std::cmp::Reverse(bytes.len()));
        Needles(needles)
    }

    /// The first path in `reader`. A match counts only where the name ends: `/home/a` is not in `/home/abc`.
    fn find(&self, reader: &mut dyn Read) -> io::Result<Option<&'static str>> {
        let longest = self.0.first().map_or(0, |(bytes, _)| bytes.len());
        let mut held: Vec<u8> = Vec::with_capacity(2 * CHUNK);
        loop {
            let read = (&mut *reader).take(CHUNK as u64).read_to_end(&mut held)?;
            let end = read == 0;
            // Starts that have the whole longest path and the byte after it in hand; at the end, all of them.
            let decided = if end {
                held.len()
            } else {
                held.len().saturating_sub(longest)
            };
            for at in 0..decided {
                let rest = &held[at..];
                for (bytes, kind) in &self.0 {
                    if rest.starts_with(bytes)
                        && !rest.get(bytes.len()).is_some_and(|next| {
                            next.is_ascii_alphanumeric() || b"._-".contains(next)
                        })
                    {
                        return Ok(Some(kind));
                    }
                }
            }
            if end {
                return Ok(None);
            }
            held.drain(..decided);
        }
    }
}

/// Refuse the first finished file (or archive member) that holds a path of this machine.
pub(crate) fn require_no_build_paths(
    files: &BTreeMap<String, PathBuf>,
    needles: &Needles,
) -> Result<()> {
    for (name, path) in files {
        let mut file = fs::File::open(path)?;
        look(name, &mut file, needles, 0)?;
    }
    Ok(())
}

fn unreadable(name: &str, error: impl std::fmt::Display) -> crate::Error {
    Error::Failed(format!(
        "cannot read {name} to look for build paths: {error}"
    ))
}

/// One file or member: opened when its first bytes say it is an archive, read as it is otherwise.
fn look(name: &str, reader: &mut dyn Read, needles: &Needles, depth: usize) -> Result<()> {
    let mut head = Vec::new();
    (&mut *reader)
        .take(512)
        .read_to_end(&mut head)
        .map_err(|error| unreadable(name, error))?;
    let starts = |magic: &[u8]| depth < DEPTH && head.starts_with(magic);
    let gzip = starts(&[0x1f, 0x8b]);
    let zip = starts(b"PK\x03\x04");
    let tar = depth < DEPTH && head.get(257..262) == Some(b"ustar".as_slice());
    let closed = [
        (starts(b"\xfd7zXZ\0"), "xz"),
        (starts(&[0x28, 0xb5, 0x2f, 0xfd]), "zstd"),
        (
            starts(b"BZh") && head.get(4..10) == Some(b"1AY&SY".as_slice()),
            "bzip2",
        ),
    ];
    if let Some((_, format)) = closed.iter().find(|(is, _)| *is) {
        return Err(Error::Refused(format!(
            "{name} is {format}-compressed: cidr cannot look inside it for build paths; pack it with gzip or zip"
        )));
    }
    let mut whole = Cursor::new(head.clone()).chain(reader);
    if gzip {
        let mut inner = flate2::read::MultiGzDecoder::new(whole);
        return look(name, &mut inner, needles, depth + 1);
    }
    if tar {
        let mut archive = tar::Archive::new(whole);
        for entry in archive.entries().map_err(|error| unreadable(name, error))? {
            let mut entry = entry.map_err(|error| unreadable(name, error))?;
            let member = format!("{name}: {}", String::from_utf8_lossy(&entry.path_bytes()));
            // A link's target is in the header, not in the contents.
            if let Some(target) = entry.link_name_bytes() {
                look(&member, &mut target.as_ref(), needles, DEPTH)?;
            }
            look(&member, &mut entry, needles, depth + 1)?;
        }
        return Ok(());
    }
    if zip {
        let mut bytes = Vec::new();
        whole
            .read_to_end(&mut bytes)
            .map_err(|error| unreadable(name, error))?;
        let mut archive =
            zip::ZipArchive::new(Cursor::new(bytes)).map_err(|error| unreadable(name, error))?;
        for index in 0..archive.len() {
            let mut entry = archive
                .by_index(index)
                .map_err(|error| unreadable(name, error))?;
            let member = format!("{name}: {}", entry.name());
            look(&member, &mut entry, needles, depth + 1)?;
        }
        return Ok(());
    }
    match needles
        .find(&mut whole)
        .map_err(|error| unreadable(name, error))?
    {
        Some(kind) => Err(Error::Refused(format!(
            "{name} holds the path of the building machine's {kind}: a released file names no machine"
        ))),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn needles() -> Needles {
        Needles::new(Path::new("/work/slot/repo"), |name| match name {
            "HOME" => Some("/home/builder".into()),
            "RUSTUP_HOME" => Some("/opt/rustup".into()),
            _ => None,
        })
    }

    fn verdict(bytes: &[u8]) -> std::result::Result<(), String> {
        look("file", &mut Cursor::new(bytes), &needles(), 0).map_err(|error| error.to_string())
    }

    fn gzip(bytes: &[u8]) -> Vec<u8> {
        let mut out = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        out.write_all(bytes).unwrap();
        out.finish().unwrap()
    }

    fn tar_of(name: &str, bytes: &[u8]) -> Vec<u8> {
        let mut out = tar::Builder::new(Vec::new());
        let mut header = tar::Header::new_ustar();
        header.set_size(bytes.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        out.append_data(&mut header, name, bytes).unwrap();
        out.into_inner().unwrap()
    }

    fn zip_of(name: &str, bytes: &[u8]) -> Vec<u8> {
        let mut out = zip::ZipWriter::new(Cursor::new(Vec::new()));
        out.start_file(name, zip::write::SimpleFileOptions::default())
            .unwrap();
        out.write_all(bytes).unwrap();
        out.finish().unwrap().into_inner()
    }

    #[test]
    fn each_kind_of_path_is_named_the_most_specific_one_first() {
        for (text, kind) in [
            ("at /work/slot/repo/src/main.rs", "workspace"),
            ("/home/builder/.cargo/registry/src/x", "CARGO_HOME"),
            ("/opt/rustup/toolchains/stable", "RUSTUP_HOME"),
            ("/home/builder/notes", "home folder"),
            ("ends here: /home/builder", "home folder"),
        ] {
            let error = verdict(text.as_bytes()).unwrap_err();
            assert!(error.contains(&format!("machine's {kind}:")), "{error}");
        }
    }

    #[test]
    fn a_neutral_path_and_a_longer_name_are_not_the_machine() {
        verdict(b"/src/main.rs /cargo/serde /rustc/abc /home/builders/x /work/slot/repository")
            .unwrap();
    }

    #[test]
    fn a_path_across_two_reads_is_found() {
        for before in CHUNK - 40..CHUNK + 4 {
            let mut bytes = vec![0; before + 512];
            bytes.extend_from_slice(b"/home/builder/x");
            bytes.extend_from_slice(&[0; 100]);
            assert!(verdict(&bytes).is_err(), "at {before}");
        }
    }

    #[test]
    fn archives_are_opened_and_the_member_is_named() {
        let dirty = b"panic at /home/builder/.cargo/registry";
        for (bytes, member) in [
            (gzip(dirty), "file"),
            (gzip(&tar_of("bin/tool", dirty)), "file: bin/tool"),
            (tar_of("bin/tool", dirty), "file: bin/tool"),
            (zip_of("bin/tool", dirty), "file: bin/tool"),
            (gzip(&tar_of("inner.gz", &gzip(dirty))), "file: inner.gz"),
        ] {
            let error = verdict(&bytes).unwrap_err();
            assert!(
                error.contains(&format!("{member} holds the path")),
                "{error}"
            );
        }
        let clean = b"panic at /cargo/serde";
        verdict(&gzip(&tar_of("bin/tool", clean))).unwrap();
        verdict(&zip_of("bin/tool", clean)).unwrap();
    }

    #[test]
    fn a_compression_that_cannot_be_opened_is_refused() {
        let error = verdict(&[0xfd, b'7', b'z', b'X', b'Z', 0, 1, 2]).unwrap_err();
        assert!(error.contains("xz-compressed"), "{error}");
    }
}
