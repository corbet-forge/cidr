//! A released file never holds a path of the machine that built it: `release build` reads every finished file, and
//! the members of the archives among them, and refuses one that names the workspace, `CARGO_HOME`, `RUSTUP_HOME` or
//! the home folder. A public file names no machine, and a build elsewhere can only equal a file that holds none.
//! There is no switch: the repair is in the build (`--remap-path-prefix`, `-ffile-prefix-map`, `-trimpath`).

use crate::Error;
use crate::Result;
use ruzstd::decoding::{errors::FrameDecoderError, FrameDecoder};
use std::{
    collections::BTreeMap,
    ffi::OsString,
    fs,
    io::{self, Chain, Cursor, Read},
    path::{Path, PathBuf},
};

/// How deep an archive inside an archive is opened; anything deeper is read as plain bytes.
const DEPTH: usize = 4;
const CHUNK: usize = 1 << 16;
/// What unpacking may hold in memory: the xz dictionary (`xz -9` wants 64 MiB). A zstd window is bounded by the
/// decoder's own limit of 128 MiB. A file that wants more is one `release build` cannot read, and it is refused.
const XZ_MEMORY_KIB: u32 = 256 * 1024;
const ZSTD: [u8; 4] = [0x28, 0xb5, 0x2f, 0xfd];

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

    /// Another path no released file may hold.
    pub(crate) fn also(&mut self, path: &Path, kind: &'static str) {
        let bytes = path
            .to_string_lossy()
            .trim_end_matches('/')
            .to_owned()
            .into_bytes();
        if bytes.len() > 1 && path.is_absolute() && !self.0.iter().any(|(have, _)| *have == bytes) {
            self.0.push((bytes, kind));
            self.0
                .sort_by_key(|(bytes, _)| std::cmp::Reverse(bytes.len()));
        }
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
    let mut error = error.to_string();
    // The xz reader names its own setting; whoever packs the file needs the bound.
    if error.contains("mem_limit_kb") {
        error = format!(
            "its xz dictionary needs more than the {} MiB cidr unpacks with",
            XZ_MEMORY_KIB / 1024
        );
    }
    Error::Failed(format!(
        "cannot read {name} to look for build paths: {error}"
    ))
}

/// The contents of a compressed file, then whatever its reader left of them (a tar ends before its stream does), so
/// that damage anywhere in the stream is met.
fn unpacked(name: &str, inner: &mut dyn Read, needles: &Needles, depth: usize) -> Result<()> {
    look(name, inner, needles, depth + 1)?;
    io::copy(inner, &mut io::sink()).map_err(|error| unreadable(name, error))?;
    Ok(())
}

/// One zstd frame, its magic number handed back in front of the input it came from.
type Frame<R> = ruzstd::decoding::StreamingDecoder<Chain<Cursor<[u8; 4]>, R>, FrameDecoder>;

/// Every frame of a zstd stream, one after the other, each checked against its checksum when it carries one. Anything
/// else after a frame is an error: it would be bytes of the file that nothing looked at.
struct Zstd<R: Read> {
    input: Option<R>,
    frame: Option<Frame<R>>,
}

impl<R: Read> Zstd<R> {
    fn new(input: R) -> Zstd<R> {
        Zstd {
            input: Some(input),
            frame: None,
        }
    }
}

impl<R: Read> Read for Zstd<R> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        loop {
            if let Some(frame) = &mut self.frame {
                let read = frame.read(out)?;
                if read > 0 {
                    return Ok(read);
                }
                let stored = frame.decoder.get_checksum_from_data();
                if stored.is_some() && stored != frame.decoder.get_calculated_checksum() {
                    return Err(io::Error::other("zstd checksum does not match"));
                }
                self.input = self
                    .frame
                    .take()
                    .map(|frame| frame.into_inner().into_inner().1);
            }
            let Some(mut input) = self.input.take() else {
                return Ok(0);
            };
            let mut magic = [0; 4];
            let mut have = 0;
            while have < magic.len() {
                match input.read(&mut magic[have..])? {
                    0 => break,
                    read => have += read,
                }
            }
            if have == 0 {
                return Ok(0);
            }
            if magic != ZSTD {
                return Err(io::Error::other("bytes that are no zstd frame"));
            }
            let source = Cursor::new(magic).chain(input);
            let frame =
                ruzstd::decoding::StreamingDecoder::new(source).map_err(|error| match error {
                    FrameDecoderError::WindowSizeTooBig { max, .. } => io::Error::other(format!(
                        "its zstd window needs more than the {} MiB cidr unpacks with",
                        max >> 20
                    )),
                    error => io::Error::other(error),
                })?;
            self.frame = Some(frame);
        }
    }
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
    let xz = starts(b"\xfd7zXZ\0");
    // A zstd stream may begin with a skippable frame (magic 0x184D2A50 to 5F); it is refused with its file.
    let zstd = starts(&ZSTD)
        || (depth < DEPTH && head.get(1..4) == Some(&[0x2a, 0x4d, 0x18]) && head[0] >> 4 == 5);
    let zip = starts(b"PK\x03\x04");
    let tar = depth < DEPTH && head.get(257..262) == Some(b"ustar".as_slice());
    if starts(b"BZh") && head.get(4..10) == Some(b"1AY&SY".as_slice()) {
        return Err(Error::Refused(format!(
            "{name} is bzip2-compressed: cidr cannot look inside it for build paths; pack it with gzip, xz, zstd or zip"
        )));
    }
    let mut whole = Cursor::new(head.clone()).chain(reader);
    if gzip {
        let mut inner = flate2::read::MultiGzDecoder::new(whole);
        return unpacked(name, &mut inner, needles, depth);
    }
    if xz {
        let mut inner = lzma_rust2::XzReader::new_mem_limit(whole, true, XZ_MEMORY_KIB);
        return unpacked(name, &mut inner, needles, depth);
    }
    if zstd {
        let mut inner = Zstd::new(whole);
        return unpacked(name, &mut inner, needles, depth);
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
            let member = format!("{name}: {}", String::from_utf8_lossy(entry.name_raw()));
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

    fn xz(bytes: &[u8]) -> Vec<u8> {
        let mut out =
            lzma_rust2::XzWriter::new(Vec::new(), lzma_rust2::XzOptions::with_preset(6)).unwrap();
        out.write_all(bytes).unwrap();
        out.finish().unwrap()
    }

    fn zstd(bytes: &[u8]) -> Vec<u8> {
        ruzstd::encoding::compress_to_vec(bytes, ruzstd::encoding::CompressionLevel::Fastest)
    }

    #[test]
    fn a_path_in_a_member_of_a_tar_xz_and_a_tar_zst_is_found() {
        let dirty = b"panic at /home/builder/.cargo/registry";
        let tar = tar_of("bin/tool", dirty);
        let (first, second) = tar.split_at(700);
        for bytes in [
            xz(&tar),
            zstd(&tar),
            [xz(first), xz(second)].concat(),
            [zstd(first), zstd(second)].concat(),
        ] {
            let error = verdict(&bytes).unwrap_err();
            assert!(error.contains("file: bin/tool holds the path"), "{error}");
        }
        let clean = tar_of("bin/tool", b"panic at /cargo/serde");
        verdict(&xz(&clean)).unwrap();
        verdict(&zstd(&clean)).unwrap();
        // A second frame behind a clean one is read like the first.
        for bytes in [
            [xz(b"clean"), xz(dirty)].concat(),
            [zstd(b"clean"), zstd(dirty)].concat(),
        ] {
            let error = verdict(&bytes).unwrap_err();
            assert!(error.contains("CARGO_HOME"), "{error}");
        }
    }

    #[test]
    fn what_the_zstd_and_xz_programs_write_is_read() {
        // Three lines naming a CARGO_HOME, packed by `zstd -19 --check` and by `xz -9`.
        let written: [&[u8]; 2] = [
            &[
                0x28, 0xb5, 0x2f, 0xfd, 0x04, 0x68, 0x85, 0x01, 0x00, 0x84, 0x02, 0x70, 0x61, 0x6e,
                0x69, 0x63, 0x20, 0x61, 0x74, 0x20, 0x2f, 0x68, 0x6f, 0x6d, 0x65, 0x2f, 0x62, 0x75,
                0x69, 0x6c, 0x64, 0x65, 0x72, 0x2f, 0x2e, 0x63, 0x61, 0x72, 0x67, 0x6f, 0x2f, 0x72,
                0x65, 0x67, 0x69, 0x73, 0x74, 0x72, 0x79, 0x0a, 0x70, 0x01, 0x00, 0x50, 0x85, 0xaa,
                0x32, 0x49, 0x0e, 0xef, 0x79,
            ],
            &[
                0xfd, 0x37, 0x7a, 0x58, 0x5a, 0x00, 0x00, 0x04, 0xe6, 0xd6, 0xb4, 0x46, 0x04, 0xc0,
                0x36, 0x75, 0x21, 0x01, 0x1c, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
                0xb0, 0x65, 0xb1, 0x37, 0xe0, 0x00, 0x74, 0x00, 0x2e, 0x5d, 0x00, 0x38, 0x18, 0x4a,
                0x21, 0x63, 0x1f, 0x08, 0xe5, 0xa7, 0x88, 0x4c, 0xc9, 0x74, 0xf2, 0x8b, 0x1b, 0xa8,
                0x6f, 0xb6, 0xdc, 0xc5, 0x2a, 0xdf, 0x1a, 0xcb, 0xcd, 0xfa, 0xa6, 0xa7, 0x73, 0x74,
                0x52, 0xe6, 0xa6, 0x15, 0x13, 0x69, 0x78, 0xe7, 0x69, 0x2b, 0xd3, 0xb9, 0x30, 0x00,
                0x00, 0x00, 0x00, 0x00, 0x63, 0xe5, 0xba, 0x2d, 0x7e, 0x41, 0x03, 0xc0, 0x00, 0x01,
                0x52, 0x75, 0x4e, 0x0f, 0x64, 0x88, 0x1f, 0xb6, 0xf3, 0x7d, 0x01, 0x00, 0x00, 0x00,
                0x00, 0x04, 0x59, 0x5a,
            ],
        ];
        for bytes in written {
            let error = verdict(bytes).unwrap_err();
            assert!(error.contains("CARGO_HOME"), "{error}");
        }
    }

    #[test]
    fn a_damaged_or_cut_archive_is_refused() {
        let clean = tar_of("bin/tool", b"panic at /cargo/serde");
        for good in [xz(&clean), zstd(&clean), gzip(&clean)] {
            verdict(&good).unwrap();
            // The end holds the checksum: cut off, changed, or followed by something else.
            let cut = &good[..good.len() - 3];
            let mut changed = good.clone();
            let at = changed.len() - 3;
            changed[at] ^= 0x55;
            let trailed = [good.as_slice(), b"/home/builder/x"].concat();
            for bad in [cut, &changed, &trailed] {
                let error = verdict(bad).unwrap_err();
                assert!(error.contains("cannot read file"), "{error}");
            }
        }
    }

    #[test]
    fn a_file_that_wants_more_memory_than_the_bound_is_refused_and_says_which() {
        // A zstd frame declaring a 256 MiB window, and a small `xz` stream declaring a 512 MiB dictionary.
        let zstd: &[u8] = &[0x28, 0xb5, 0x2f, 0xfd, 0x00, 0x90, 0x01, 0x00, 0x00];
        let xz: &[u8] = &[
            0xfd, 0x37, 0x7a, 0x58, 0x5a, 0x00, 0x00, 0x04, 0xe6, 0xd6, 0xb4, 0x46, 0x03, 0xc0,
            0x09, 0x05, 0x21, 0x01, 0x22, 0x00, 0x00, 0x00, 0x00, 0x00, 0x2b, 0x9b, 0xaf, 0xc2,
            0x01, 0x00, 0x04, 0x63, 0x6c, 0x65, 0x61, 0x6e, 0x00, 0x00, 0x00, 0x00, 0x32, 0x1b,
            0x17, 0xf2, 0x02, 0xd4, 0xe5, 0xb8, 0x00, 0x01, 0x21, 0x05, 0x47, 0x54, 0x73, 0xdc,
            0x1f, 0xb6, 0xf3, 0x7d, 0x01, 0x00, 0x00, 0x00, 0x00, 0x04, 0x59, 0x5a,
        ];
        for (bytes, bound) in [
            (zstd, "zstd window needs more than the 128 MiB"),
            (xz, "xz dictionary needs more than the 256 MiB"),
        ] {
            let error = verdict(bytes).unwrap_err();
            assert!(error.contains(bound), "{error}");
        }
    }

    #[test]
    fn a_compression_that_cannot_be_opened_is_refused() {
        let error = verdict(b"BZh91AY&SY and more").unwrap_err();
        assert!(error.contains("bzip2-compressed"), "{error}");
        let skippable = [&[0x50, 0x2a, 0x4d, 0x18, 1, 0, 0, 0, 0][..], &zstd(b"x")].concat();
        let error = verdict(&skippable).unwrap_err();
        assert!(error.contains("cannot read file"), "{error}");
    }
}
