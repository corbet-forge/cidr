//! The Scoop manifest of a release: a pure function of the release record and the program's `[scoop]` fields.
//!
//! Scoop installs a downloaded executable under the name after `#/` in the address, so the asset (named for the version
//! and the platform) is installed as `<binary>.exe`. One architecture entry per Windows platform of the record, the
//! sha256 of the asset, nothing else: the file is generated for each release, so it carries no `checkver` and no
//! `autoupdate`.
use super::super::record::Record;
use crate::decl::ScoopDecl;
use crate::{Error, Result};
use serde::Serialize;

fn refused(message: impl Into<String>) -> Error {
    Error::Refused(message.into())
}

fn binary<'a>(decl: &'a ScoopDecl, program: &'a str) -> &'a str {
    decl.binary.as_deref().unwrap_or(program)
}

/// Where the manifest lives in the bucket.
pub fn path(decl: &ScoopDecl, program: &str) -> String {
    format!("bucket/{}.json", binary(decl, program))
}

#[derive(Serialize)]
struct Entry {
    url: String,
    hash: String,
}

#[derive(Serialize)]
struct Architecture {
    #[serde(rename = "64bit", skip_serializing_if = "Option::is_none")]
    x64: Option<Entry>,
    #[serde(skip_serializing_if = "Option::is_none")]
    arm64: Option<Entry>,
}

#[derive(Serialize)]
struct Manifest {
    version: String,
    description: String,
    homepage: String,
    license: String,
    architecture: Architecture,
    bin: String,
}

/// The manifest of the release `record`, for the program `program`.
pub fn manifest(record: &Record, decl: &ScoopDecl, program: &str) -> Result<String> {
    let binary = binary(decl, program);
    let entry = |platform: &str| {
        record.asset_for(platform).map(|asset| Entry {
            url: format!("{}#/{binary}.exe", asset.url),
            hash: asset.sha256.clone(),
        })
    };
    let architecture = Architecture {
        x64: entry("windows-x86_64"),
        arm64: entry("windows-arm64"),
    };
    if architecture.x64.is_none() && architecture.arm64.is_none() {
        return Err(refused(format!(
            "the release {} holds no asset for a Windows platform",
            record.tag
        )));
    }
    let manifest = Manifest {
        version: record.version.clone(),
        description: decl.description.clone(),
        homepage: decl.homepage.clone(),
        license: decl.license.clone(),
        architecture,
        bin: format!("{binary}.exe"),
    };
    // Scoop's own files indent by four.
    let mut out = Vec::new();
    let formatter = serde_json::ser::PrettyFormatter::with_indent(b"    ");
    let mut serializer = serde_json::Serializer::with_formatter(&mut out, formatter);
    manifest.serialize(&mut serializer)?;
    out.push(b'\n');
    String::from_utf8(out).map_err(|_| refused("the manifest is not text"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::release::record::Asset;

    fn asset(name: &str, platform: Option<&str>, n: u8) -> Asset {
        Asset {
            name: name.into(),
            platform: platform.map(str::to_owned),
            size: 10,
            sha256: format!("{n:02x}").repeat(32),
            url: format!("https://forge.example/team/cdct/releases/download/v1.2.0/{name}"),
        }
    }

    fn record(assets: Vec<Asset>) -> Record {
        Record {
            schema: 1,
            program: "cdct".into(),
            product: None,
            version: "1.2.0".into(),
            class: "minor".into(),
            commit: "0123456789abcdef0123456789abcdef01234567".into(),
            tag: "v1.2.0".into(),
            release_url: "https://forge.example/team/cdct/releases/tag/v1.2.0".into(),
            assets,
            packages: Vec::new(),
        }
    }

    fn decl() -> ScoopDecl {
        ScoopDecl {
            description: "Unlock and verify the fleet's disks".into(),
            homepage: "https://cdct.example".into(),
            license: "LGPL-3.0-only".into(),
            binary: None,
        }
    }

    #[test]
    fn the_manifest_of_a_windows_release_is_the_expected_file() {
        let text = manifest(
            &record(vec![
                asset("cdct-v1.2.0-linux-x86_64", Some("linux-x86_64"), 1),
                asset("cdct-v1.2.0-windows-arm64.exe", Some("windows-arm64"), 2),
                asset("cdct-v1.2.0-windows-x86_64.exe", Some("windows-x86_64"), 3),
            ]),
            &decl(),
            "cdct",
        )
        .unwrap();
        let golden = include_str!("../../../tests/golden/scoop/cdct.json");
        if std::env::var_os("UPDATE_GOLDEN").is_some() {
            std::fs::write(
                concat!(env!("CARGO_MANIFEST_DIR"), "/tests/golden/scoop/cdct.json"),
                &text,
            )
            .unwrap();
        } else {
            assert_eq!(text, golden);
        }
        // It is JSON, and the hash and address come from the record.
        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["architecture"]["64bit"]["hash"], "03".repeat(32));
        assert_eq!(value["bin"], "cdct.exe");
        assert_eq!(path(&decl(), "cdct"), "bucket/cdct.json");
    }

    #[test]
    fn one_architecture_alone_is_enough_and_none_is_refused() {
        let text = manifest(
            &record(vec![asset("cdct.exe", Some("windows-x86_64"), 3)]),
            &ScoopDecl {
                binary: Some("cd".into()),
                ..decl()
            },
            "cdct",
        )
        .unwrap();
        assert!(text.contains("\"64bit\"") && !text.contains("arm64"));
        assert!(text.contains("releases/download/v1.2.0/cdct.exe#/cd.exe"));
        let error = manifest(
            &record(vec![asset("cdct", Some("linux-x86_64"), 1)]),
            &decl(),
            "cdct",
        )
        .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("no asset for a Windows platform"),
            "{error}"
        );
    }
}
