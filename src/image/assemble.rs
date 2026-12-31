//! Writes the image from bytes that are already here: a layer for each entry of the table, the configuration, the manifest.
//!
//! Called by [`super::build`]. It reads nothing and asks nobody, and it holds no time, owner or name of the machine, so
//! that the same input gives the same bytes and therefore the same digest.

use super::{digest_of, image_path, is_digest};
use crate::{Error, Result};
use serde_json::{json, Value};
use std::io::{Read, Write};

const OCI_MANIFEST: &str = "application/vnd.oci.image.manifest.v1+json";
const OCI_CONFIG: &str = "application/vnd.oci.image.config.v1+json";
const OCI_LAYER: &str = "application/vnd.oci.image.layer.v1.tar+gzip";
/// The one time written anywhere in an image: the start of Unix time.
const EPOCH: &str = "1970-01-01T00:00:00Z";

/// One file of the layer; `path` has no leading `/`.
pub struct File {
    pub path: String,
    pub bytes: Vec<u8>,
    pub executable: bool,
}

/// How a container of the image starts.
pub struct Start {
    pub command: Vec<String>,
    pub user: String,
    pub architecture: &'static str,
}

/// The base as its registry serves it: the manifest of one platform, and that manifest's configuration.
pub struct BaseImage {
    pub manifest: Value,
    pub config: Value,
}

/// One layer cidr writes: the files of one entry of the table.
pub struct Layer {
    /// The layer as the registry holds it, compressed.
    pub bytes: Vec<u8>,
    pub named: Named,
}

/// What the manifest and the configuration say about a layer. It is all [`assemble`] needs, so nobody has to hold the
/// bytes of every layer at once.
pub struct Named {
    /// The digest of the compressed bytes, the name of the layer on the registry.
    pub digest: String,
    pub size: usize,
    /// The digest of the tar inside.
    pub diff_id: String,
}

/// The two documents of the image.
pub struct Made {
    pub config: Vec<u8>,
    pub manifest: Vec<u8>,
}

fn refused(message: impl Into<String>) -> Error {
    Error::Refused(message.into())
}

/// The OCI name of a base layer's media type. Docker's gzip layers are the same bytes under another name; a layer the
/// registry does not hold itself ("foreign") is refused because it could not be copied.
fn layer_type(media_type: &str) -> Result<&'static str> {
    match media_type {
        "application/vnd.oci.image.layer.v1.tar" => Ok("application/vnd.oci.image.layer.v1.tar"),
        OCI_LAYER | "application/vnd.docker.image.rootfs.diff.tar.gzip" => Ok(OCI_LAYER),
        "application/vnd.oci.image.layer.v1.tar+zstd" => {
            Ok("application/vnd.oci.image.layer.v1.tar+zstd")
        }
        other => Err(refused(format!(
            "the base has a layer of the type {other:?}, which cidr does not copy"
        ))),
    }
}

/// The layers of a manifest as `(media type, digest, size)`.
pub fn layers(manifest: &Value) -> Result<Vec<(String, String, u64)>> {
    let list = manifest["layers"]
        .as_array()
        .ok_or_else(|| refused("a manifest holds no layers"))?;
    list.iter()
        .map(|layer| {
            let text = |key: &str| layer[key].as_str().map(str::to_owned);
            match (text("mediaType"), text("digest"), layer["size"].as_u64()) {
                (Some(media), Some(digest), Some(size)) if is_digest(&digest) => {
                    Ok((media, digest, size))
                }
                _ => Err(refused("a layer lacks its type, sha256 digest or size")),
            }
        })
        .collect()
}

/// The files of a `.tar.gz`, below `directory` (without a leading `/`). A file is executable when the archive says so for
/// its owner; its directories are not taken, as [`tar_of`] writes none. Anything else in it (a link, a device), a path
/// that leaves the directory and an archive without a file are refused.
pub fn unpack(directory: &str, archive: &[u8]) -> Result<Vec<File>> {
    let mut files = Vec::new();
    let mut tar = tar::Archive::new(flate2::read::MultiGzDecoder::new(archive));
    for entry in tar.entries()? {
        let mut entry = entry?;
        let bytes = entry.path_bytes().into_owned();
        let name = std::str::from_utf8(&bytes)
            .map_err(|_| {
                refused(format!(
                    "the archive of /{directory} has a name that is no text"
                ))
            })?
            .to_owned();
        match entry.header().entry_type() {
            tar::EntryType::Directory => continue,
            tar::EntryType::Regular => {}
            other => {
                return Err(refused(format!(
                "{name:?} in the archive of /{directory} is a {other:?}: only files are unpacked"
            )))
            }
        }
        let inside = name.strip_prefix("./").unwrap_or(&name);
        let path = image_path(&format!("/{directory}/{inside}"))?.to_owned();
        let executable = entry.header().mode()? & 0o100 != 0;
        let mut bytes = Vec::new();
        entry.read_to_end(&mut bytes)?;
        files.push(File {
            path,
            bytes,
            executable,
        });
    }
    if files.is_empty() {
        return Err(refused(format!(
            "the archive of /{directory} holds no file"
        )));
    }
    Ok(files)
}

/// A tar of the files in the order of their paths, with fixed time, owner and modes. Parent directories are not listed:
/// whoever unpacks the layer makes the missing ones, and a listed one would overwrite the base's own modes.
fn tar_of(mut files: Vec<File>) -> Result<Vec<u8>> {
    files.sort_by(|a, b| a.path.cmp(&b.path));
    let mut tar = tar::Builder::new(Vec::new());
    for file in files {
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Regular);
        header.set_size(file.bytes.len() as u64);
        header.set_mode(if file.executable { 0o755 } else { 0o644 });
        header.set_uid(0);
        header.set_gid(0);
        header.set_mtime(0);
        tar.append_data(&mut header, &file.path, file.bytes.as_slice())?;
    }
    Ok(tar.into_inner()?)
}

/// The layer of `files`. The same files give the same bytes; another version of the compressor may not, so a layer that
/// is made again is always compared with the digest its manifest names.
pub fn layer(files: Vec<File>) -> Result<Layer> {
    let tar = tar_of(files)?;
    let mut gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    gzip.write_all(&tar)?;
    let bytes = gzip.finish()?;
    let named = Named {
        digest: digest_of(&bytes),
        size: bytes.len(),
        diff_id: digest_of(&tar),
    };
    Ok(Layer { bytes, named })
}

/// The image: the base's layers, `tops` on them in their order, and the base's configuration with `start` in it. An error
/// means the base is not one this can be built on (another processor, an unknown layer, an incomplete document).
pub fn assemble(base: &BaseImage, tops: &[Named], start: &Start) -> Result<Made> {
    let mut config = base.config.clone();
    if config["os"] != "linux" || config["architecture"] != start.architecture {
        return Err(refused(format!(
            "the base is for {}/{}, the image for linux/{}",
            config["os"], config["architecture"], start.architecture
        )));
    }
    let below = layers(&base.manifest)?;
    if config["rootfs"]["type"] != "layers" {
        return Err(refused("the base's configuration has no rootfs of layers"));
    }
    let diff_ids = config["rootfs"]["diff_ids"]
        .as_array_mut()
        .ok_or_else(|| refused("the base's configuration lists no rootfs.diff_ids"))?;
    if diff_ids.len() != below.len() {
        return Err(refused(format!(
            "the base's manifest has {} layers, its configuration {}",
            below.len(),
            diff_ids.len()
        )));
    }
    diff_ids.extend(tops.iter().map(|top| json!(top.diff_id)));
    config["created"] = json!(EPOCH);
    if let Some(history) = config["history"].as_array_mut() {
        // One entry for each layer: a reader pairs the two lists by their place.
        for _ in tops {
            history.push(json!({"created": EPOCH, "created_by": "cidr release build (image)"}));
        }
    }
    // What the base sets besides (its environment, its working directory) stays.
    if !config["config"].is_object() {
        config["config"] = json!({});
    }
    let run = config["config"]
        .as_object_mut()
        .ok_or_else(|| refused("the base's configuration has no config object"))?;
    run.insert("Entrypoint".into(), json!(start.command));
    run.insert("User".into(), json!(start.user));
    // The base's default arguments would be appended to the start command.
    run.remove("Cmd");
    let config = serde_json::to_vec(&config)?;

    let mut all = Vec::new();
    for (media, digest, size) in below {
        all.push(json!({"mediaType": layer_type(&media)?, "digest": digest, "size": size}));
    }
    for top in tops {
        all.push(json!({"mediaType": OCI_LAYER, "digest": top.digest, "size": top.size}));
    }
    let manifest = serde_json::to_vec(&json!({
        "schemaVersion": 2,
        "mediaType": OCI_MANIFEST,
        "config": {"mediaType": OCI_CONFIG, "digest": digest_of(&config), "size": config.len()},
        "layers": all,
    }))?;
    Ok(Made { config, manifest })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> BaseImage {
        BaseImage {
            manifest: json!({"layers": [{"mediaType": "application/vnd.docker.image.rootfs.diff.tar.gzip",
                "digest": format!("sha256:{}", "a".repeat(64)), "size": 7}]}),
            config: json!({"os": "linux", "architecture": "amd64",
                "config": {"Env": ["PATH=/bin"], "Cmd": ["x"], "User": "0"},
                "rootfs": {"type": "layers", "diff_ids": [format!("sha256:{}", "b".repeat(64))]},
                "history": [{"created_by": "base"}]}),
        }
    }

    fn start() -> Start {
        Start {
            command: vec!["/app/prog".into()],
            user: "65532".into(),
            architecture: "amd64",
        }
    }

    fn files(reversed: bool) -> Vec<File> {
        let mut files = vec![
            File {
                path: "app/prog".into(),
                bytes: b"prog".to_vec(),
                executable: true,
            },
            File {
                path: "etc/prog.conf".into(),
                bytes: b"conf".to_vec(),
                executable: false,
            },
        ];
        if reversed {
            files.reverse();
        }
        files
    }

    #[test]
    fn the_same_files_give_the_same_layer() {
        let first = layer(files(false)).unwrap();
        // Another order of the files and another moment change nothing.
        std::thread::sleep(std::time::Duration::from_millis(1100));
        let second = layer(files(true)).unwrap();
        assert_eq!(first.bytes, second.bytes);
        assert_eq!(first.named.digest, digest_of(&second.bytes));
    }

    #[test]
    fn the_layers_lie_on_the_base_and_the_start_is_the_tables() {
        let mut all = files(false);
        let settings = layer(all.split_off(1)).unwrap();
        let program = layer(all).unwrap();
        let bytes = program.bytes.clone();
        let tops = [program.named, settings.named];
        let made = assemble(&base(), &tops, &start()).unwrap();
        let config: Value = serde_json::from_slice(&made.config).unwrap();
        assert_eq!(config["config"]["Entrypoint"], json!(["/app/prog"]));
        assert_eq!(config["config"]["User"], "65532");
        assert_eq!(config["config"]["Env"], json!(["PATH=/bin"]));
        assert!(config["config"].get("Cmd").is_none());
        let manifest: Value = serde_json::from_slice(&made.manifest).unwrap();
        let named = layers(&manifest).unwrap();
        assert_eq!(named.len(), 3);
        assert_eq!(named[0].0, OCI_LAYER);
        // The manifest, the list of the uncompressed layers and the history name the same layers in the same order.
        for (at, top) in tops.iter().enumerate() {
            assert_eq!(named[at + 1].1, top.digest);
            assert_eq!(config["rootfs"]["diff_ids"][at + 1], json!(top.diff_id));
        }
        assert_eq!(config["history"].as_array().unwrap().len(), 3);
        let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(bytes.as_slice()));
        let mut held = Vec::new();
        let seen: Vec<(String, u32, u64)> = tar
            .entries()
            .unwrap()
            .map(|entry| {
                let mut entry = entry.unwrap();
                let header = entry.header();
                let one = (
                    entry.path().unwrap().display().to_string(),
                    header.mode().unwrap(),
                    header.mtime().unwrap(),
                );
                std::io::Read::read_to_end(&mut entry, &mut held).unwrap();
                one
            })
            .collect();
        assert_eq!(seen, [("app/prog".to_owned(), 0o755, 0)]);
        assert_eq!(held, b"prog");
    }

    #[test]
    fn a_base_of_another_processor_is_refused() {
        let mut other = base();
        other.config["architecture"] = json!("arm64");
        assert!(assemble(&other, &[], &start()).is_err());
    }
}
