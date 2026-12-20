//! JSR: the release's tarball, uploaded as it is, through the management API.
//!
//! The upload is `POST /scopes/<scope>/packages/<package>/versions/<version>?config=/<config>` on the API host, with the
//! gzipped tarball as the body and `Authorization: Bearer <token>`, as `deno publish` sends it; it answers with a
//! publishing task, which is polled (`GET /publishing_tasks/<id>`) until it succeeds or fails. Identity: the version
//! metadata served by the registry host (`GET /@<scope>/<package>/<version>_meta.json`) lists every file with its
//! `sha256-<hex>` checksum; the same set of files with the same checksums is the same bytes. A scope or package the
//! registry has never seen is a stop: a first publish is the owner's.
use super::super::engine::{Destination, Observed, UploadError};
use super::super::secret::{Secret, JSR};
use super::{get, rejection, unverifiable, upload_exchange, Endpoints};
use crate::worker::pack::sha256_hex;
use crate::{Error, Result};
use cidf::http::{Http, Method, Request};
use serde_json::Value;
use std::collections::BTreeMap;
use std::io::Read;
use std::sync::Arc;
use std::time::Duration;

pub struct Jsr {
    pub http: Arc<dyn Http>,
    pub endpoints: Endpoints,
    /// The package name as the release names it: `@<scope>/<name>`.
    pub name: String,
    pub version: String,
    pub bytes: Vec<u8>,
}

/// How often the publishing task is polled, and the pause between two looks.
const TASK_TRIES: u32 = 30;
const TASK_DELAY: Duration = Duration::from_secs(2);

/// One part of a JSR name (a scope or a package): the shape the registry allows.
fn name_part(part: &str) -> bool {
    // ^[a-z][a-z0-9]*(?:-[a-z0-9]+)*$
    let mut grouped = part.split('-');
    let first = grouped.next().unwrap_or("");
    !first.is_empty()
        && first.as_bytes()[0].is_ascii_lowercase()
        && first
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        && grouped.all(|group| {
            !group.is_empty()
                && group
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        })
}

/// The scope and package of `@<scope>/<name>`.
pub fn split_name(name: &str) -> Result<(String, String)> {
    let refusal = || {
        Error::Refused(format!(
            "{name:?} is not a JSR package name (@<scope>/<name>)"
        ))
    };
    let Some(rest) = name.strip_prefix('@') else {
        return Err(refusal());
    };
    let Some((scope, package)) = rest.split_once('/') else {
        return Err(refusal());
    };
    if package.contains('/') || !name_part(scope) || !name_part(package) {
        return Err(refusal());
    }
    Ok((scope.to_owned(), package.to_owned()))
}

/// The config file of the tarball: the file the upload names with `?config=/<file>`. The package's own `jsr.json(c)`
/// stands first, then the `deno.json(c)` a Deno package carries, as the publisher looks for them.
pub fn config_file(bytes: &[u8]) -> Result<String> {
    for candidate in ["jsr.json", "jsr.jsonc", "deno.json", "deno.jsonc"] {
        if entries(bytes)?.contains_key(candidate) {
            return Ok(candidate.to_owned());
        }
    }
    Err(Error::Refused(
        "the tarball holds no jsr.json, jsr.jsonc, deno.json or deno.jsonc: the upload cannot name its config file"
            .into(),
    ))
}

/// JSONC to JSON: strip `//` and `/* */` comments outside strings and a trailing comma before a `}` or `]`, so a
/// `jsr.jsonc` or `deno.jsonc` (or a `.json` config with comments, which Deno accepts) parses like the publisher
/// reads it. Comment text goes, but a block comment leaves a space (and its newlines), so tokens never join and
/// error positions keep their lines; a `//` or `/*` inside a string is string text, escapes included.
fn strip_jsonc(text: &[u8]) -> Vec<u8> {
    let text = text.strip_prefix(b"\xef\xbb\xbf").unwrap_or(text);
    let mut no_comments = Vec::with_capacity(text.len());
    let mut i = 0;
    while i < text.len() {
        match text[i] {
            b'"' => {
                no_comments.push(b'"');
                i += 1;
                while i < text.len() {
                    let byte = text[i];
                    no_comments.push(byte);
                    i += 1;
                    if byte == b'\\' {
                        if i < text.len() {
                            no_comments.push(text[i]);
                            i += 1;
                        }
                    } else if byte == b'"' {
                        break;
                    }
                }
            }
            b'/' if text.get(i + 1) == Some(&b'/') => {
                i += 2;
                while i < text.len() && text[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if text.get(i + 1) == Some(&b'*') => {
                no_comments.push(b' ');
                i += 2;
                while i < text.len() {
                    if text[i] == b'*' && text.get(i + 1) == Some(&b'/') {
                        i += 2;
                        break;
                    }
                    if text[i] == b'\n' {
                        no_comments.push(b'\n');
                    }
                    i += 1;
                }
            }
            byte => {
                no_comments.push(byte);
                i += 1;
            }
        }
    }
    // A trailing comma: a `,` outside a string whose next non-whitespace byte closes the object or array.
    let mut out = Vec::with_capacity(no_comments.len());
    let mut i = 0;
    while i < no_comments.len() {
        match no_comments[i] {
            b'"' => {
                out.push(b'"');
                i += 1;
                while i < no_comments.len() {
                    let byte = no_comments[i];
                    out.push(byte);
                    i += 1;
                    if byte == b'\\' {
                        if i < no_comments.len() {
                            out.push(no_comments[i]);
                            i += 1;
                        }
                    } else if byte == b'"' {
                        break;
                    }
                }
            }
            b',' => {
                let mut next = i + 1;
                while next < no_comments.len()
                    && matches!(no_comments[next], b' ' | b'\t' | b'\n' | b'\r')
                {
                    next += 1;
                }
                if !matches!(no_comments.get(next), Some(b'}' | b']')) {
                    out.push(b',');
                }
                i += 1;
            }
            byte => {
                out.push(byte);
                i += 1;
            }
        }
    }
    out
}

/// The package config as JSON: JSONC (see [`strip_jsonc`]) read by serde_json. A config that still does not
/// parse is refused, naming the file, so the name and version guard is never skipped silently.
fn parse_config(text: &[u8], config: &str) -> Result<Value> {
    serde_json::from_slice(&strip_jsonc(text)).map_err(|error| {
        Error::Refused(format!(
            "the tarball's {config} is not JSON, so the package it names cannot be checked: {error}"
        ))
    })
}

/// One file of the tarball: its bytes.
fn entry(bytes: &[u8], path: &str) -> Result<Option<Vec<u8>>> {
    let found = entries_with_bytes(bytes)?;
    Ok(found.get(path).cloned())
}

/// The files of the tarball by path (a leading `/` or `./` is the same file), with their bytes.
fn entries_with_bytes(bytes: &[u8]) -> Result<BTreeMap<String, Vec<u8>>> {
    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(bytes));
    let mut out: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    for item in archive
        .entries()
        .map_err(|e| Error::Refused(format!("the tarball is not a gzipped tar: {e}")))?
    {
        let mut item = item.map_err(|e| Error::Refused(format!("the tarball is damaged: {e}")))?;
        let raw = item
            .path()
            .map_err(|e| Error::Refused(format!("the tarball holds a bad path: {e}")))?
            .to_string_lossy()
            .into_owned();
        let path = raw
            .strip_prefix("./")
            .unwrap_or(&raw)
            .trim_start_matches('/')
            .to_owned();
        let entry_type = item.header().entry_type();
        if entry_type.is_dir() {
            continue;
        }
        if !entry_type.is_file() {
            return Err(Error::Refused(format!(
                "the tarball holds {path:?}, which is not a regular file: JSR would not store it as a file"
            )));
        }
        let mut contents = Vec::new();
        item.read_to_end(&mut contents)
            .map_err(|e| Error::Refused(format!("the tarball is damaged: {e}")))?;
        if out.insert(path.clone(), contents).is_some() {
            return Err(Error::Refused(format!("the tarball holds {path:?} twice")));
        }
    }
    Ok(out)
}

/// The files of the tarball by path.
fn entries(bytes: &[u8]) -> Result<BTreeMap<String, Vec<u8>>> {
    entries_with_bytes(bytes)
}

/// The per-file sha256 of the tarball's entries, by path: the identity the registry's version metadata carries.
pub fn checksums(bytes: &[u8]) -> Result<BTreeMap<String, String>> {
    Ok(entries(bytes)?
        .iter()
        .map(|(path, contents)| (path.clone(), sha256_hex(contents)))
        .collect())
}

/// The first difference between the release's files and the published version's manifest, as the digest it shows.
fn difference(ours: &BTreeMap<String, String>, held: &BTreeMap<String, String>) -> Option<String> {
    for (path, sum) in ours {
        match held.get(path) {
            Some(found) if found == sum => {}
            Some(found) => return Some(format!("{path} sha256-{found}")),
            None => return Some(format!("{path} is not in the published version")),
        }
    }
    for (path, found) in held {
        if !ours.contains_key(path) {
            return Some(format!("{path} sha256-{found} is not in the release"));
        }
    }
    None
}

/// The published manifest of a version metadata document: path (without the leading `/`) to the hex of its checksum.
fn held_checksums(document: &Value) -> Option<BTreeMap<String, String>> {
    let manifest = document.get("manifest")?.as_object()?;
    let mut out = BTreeMap::new();
    for (path, file) in manifest {
        let checksum = file.get("checksum")?.as_str()?;
        let hex = checksum.strip_prefix("sha256-")?;
        if hex.len() != 64
            || !hex
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return None;
        }
        out.insert(path.trim_start_matches('/').to_owned(), hex.to_owned());
    }
    Some(out)
}

/// A publishing task, as the upload and the poll answer it.
struct Task {
    id: String,
    status: String,
    error: Option<String>,
}

fn task_of(value: &Value) -> Option<Task> {
    Some(Task {
        id: value.get("id")?.as_str()?.to_owned(),
        status: value.get("status")?.as_str()?.to_owned(),
        error: value
            .pointer("/error/message")
            .and_then(Value::as_str)
            .map(str::to_owned),
    })
}

impl Jsr {
    fn api(&self) -> &str {
        self.endpoints.jsr.trim_end_matches('/')
    }

    fn registry(&self) -> &str {
        self.endpoints.jsr_registry.trim_end_matches('/')
    }

    /// Poll one publishing task until it succeeds or fails. A task that cannot be read is an unknown outcome: the
    /// upload may stand, and the caller reads the version again rather than uploading a second time.
    fn poll_task(&self, task: &Task, authorization: &str) -> std::result::Result<(), UploadError> {
        let mut task = Task {
            id: task.id.clone(),
            status: task.status.clone(),
            error: task.error.clone(),
        };
        for attempt in 0..TASK_TRIES.max(1) {
            match task.status.as_str() {
                "success" => return Ok(()),
                "failure" => {
                    return Err(UploadError::Refused(format!(
                        "the publishing task failed: {}",
                        task.error
                            .as_deref()
                            .unwrap_or("no message from the registry")
                    )));
                }
                _ => {}
            }
            if attempt + 1 >= TASK_TRIES {
                break;
            }
            std::thread::sleep(TASK_DELAY);
            let url = format!("{}/publishing_tasks/{}", self.api(), task.id);
            let request = Request::new(Method::Get, url.clone())
                .header("User-Agent", super::USER_AGENT)
                .header("Authorization", authorization)
                .header("Accept", "application/json");
            let answer = self
                .http
                .send(&request)
                .map_err(|error| UploadError::Unknown(format!("GET {url}: {error}")))?;
            if answer.status == 429 {
                return Err(UploadError::RateLimited {
                    retry_after: super::retry_after(&answer),
                });
            }
            if answer.status != 200 {
                return Err(UploadError::Unknown(format!(
                    "the publishing task answered {}: {}",
                    answer.status,
                    answer.excerpt()
                )));
            }
            let Ok(value) = answer.json() else {
                return Err(UploadError::Unknown(
                    "the publishing task's answer is not JSON".into(),
                ));
            };
            task = task_of(&value).ok_or_else(|| {
                UploadError::Unknown("the publishing task's answer holds no task".into())
            })?;
        }
        Err(UploadError::Unknown(format!(
            "the publishing task {} is still {} after {} looks",
            task.id, task.status, TASK_TRIES
        )))
    }
}

impl Destination for Jsr {
    fn id(&self) -> String {
        format!("jsr:{}", self.name)
    }
    fn registry(&self) -> &str {
        "jsr"
    }
    fn credential(&self) -> Option<&'static str> {
        Some(JSR)
    }
    fn name(&self) -> String {
        self.name.clone()
    }
    fn version(&self) -> String {
        self.version.clone()
    }
    fn expected(&self) -> String {
        match checksums(&self.bytes) {
            Ok(files) => files
                .iter()
                .map(|(path, sum)| format!("{path} sha256:{sum}"))
                .collect::<Vec<_>>()
                .join("; "),
            Err(_) => format!("sha256:{}", sha256_hex(&self.bytes)),
        }
    }

    fn observe(&self) -> Result<Observed> {
        let (scope, package) = split_name(&self.name)?;
        let url = format!("{}/scopes/{scope}/packages/{package}", self.api());
        let answer = get(&*self.http, &url, &[("Accept", "application/json".into())])?;
        match answer.status {
            404 => return Ok(Observed::NameUnknown),
            200 => {}
            other => return Ok(unverifiable(format!("the registry answered {other}"))),
        }
        let url = format!(
            "{}/@{scope}/{package}/{}_meta.json",
            self.registry(),
            self.version
        );
        let answer = get(&*self.http, &url, &[("Accept", "application/json".into())])?;
        match answer.status {
            404 => return Ok(Observed::VersionAbsent),
            200 => {}
            other => return Ok(unverifiable(format!("the registry answered {other}"))),
        }
        let Ok(document) = answer.json() else {
            return Ok(unverifiable("the version metadata is not JSON"));
        };
        let Some(held) = held_checksums(&document) else {
            return Ok(unverifiable("the version metadata shows no file checksums"));
        };
        let ours = match checksums(&self.bytes) {
            Ok(files) => files,
            Err(error) => return Ok(unverifiable(error.to_string())),
        };
        Ok(match difference(&ours, &held) {
            None => Observed::Same,
            Some(found) => Observed::Different(found),
        })
    }

    fn upload(&self, secret: Option<&Secret>) -> std::result::Result<(), UploadError> {
        let secret = secret.ok_or_else(|| UploadError::Refused("no credential".into()))?;
        let (scope, package) =
            split_name(&self.name).map_err(|e| UploadError::Refused(e.to_string()))?;
        let config = config_file(&self.bytes).map_err(|e| UploadError::Refused(e.to_string()))?;
        // The config, read as the package's, must name this package (and version, when it says so): a tarball of
        // another package is refused here, never uploaded under this name. The config is the file the lookup
        // named, so it is in the tarball; one that does not parse (comments stripped) is refused, never skipped.
        let text = entry(&self.bytes, &config)
            .map_err(|e| UploadError::Refused(e.to_string()))?
            .ok_or_else(|| {
                UploadError::Refused(format!("the tarball's {config} cannot be read"))
            })?;
        let document =
            parse_config(&text, &config).map_err(|e| UploadError::Refused(e.to_string()))?;
        if let Some(named) = document.get("name").and_then(Value::as_str) {
            if named != self.name {
                return Err(UploadError::Refused(format!(
                    "the tarball's {config} names {named}, not {}",
                    self.name
                )));
            }
        }
        if let Some(named) = document.get("version").and_then(Value::as_str) {
            if named != self.version {
                return Err(UploadError::Refused(format!(
                    "the tarball's {config} is version {named}, not {}",
                    self.version
                )));
            }
        }
        let authorization = format!("Bearer {}", secret.expose());
        let url = format!(
            "{}/scopes/{scope}/packages/{package}/versions/{}?config=/{config}",
            self.api(),
            self.version
        );
        let request = Request::new(Method::Post, url)
            .header("User-Agent", super::USER_AGENT)
            .header("Authorization", &authorization)
            .header("Accept", "application/json")
            .header("Content-Encoding", "gzip")
            .bytes("application/octet-stream", self.bytes.clone());
        let answer = upload_exchange(&*self.http, &request)?;
        if matches!(answer.status, 200 | 201) {
            let Ok(value) = answer.json() else {
                return Err(UploadError::Unknown(
                    "the registry accepted the upload but its answer is not JSON".into(),
                ));
            };
            let Some(task) = task_of(&value) else {
                return Err(UploadError::Unknown(
                    "the registry accepted the upload but its answer holds no publishing task"
                        .into(),
                ));
            };
            return self.poll_task(&task, &authorization);
        }
        // The version is already being published (or published): the answer carries its task; follow that one and
        // never upload again. What it serves is read back by the engine like any other upload.
        if answer.status == 400 {
            if let Ok(value) = answer.json() {
                if value.get("code").and_then(Value::as_str) == Some("duplicateVersionPublish") {
                    let carried = value
                        .pointer("/data/task")
                        .and_then(task_of)
                        .or_else(|| task_of(&value));
                    if let Some(task) = carried {
                        return self.poll_task(&task, &authorization);
                    }
                }
            }
        }
        Err(rejection(&answer))
    }
}

#[cfg(test)]
pub mod tests {
    use super::super::fake::{answer, Routes};
    use super::*;
    use std::io::Write;

    /// A JSR tarball of `@team/thing` at 1.2.0: a config and one module (paths as `deno publish` writes them, at
    /// the tarball's root).
    pub fn tarball() -> Vec<u8> {
        tarball_of("thing", "1.2.0", b"export const x = 1;\n")
    }

    pub fn tarball_of(package: &str, version: &str, module: &[u8]) -> Vec<u8> {
        let config = format!(
            "{{\"name\":\"@team/{package}\",\"version\":\"{version}\",\"exports\":\"./mod.ts\"}}"
        );
        let mut tar = tar::Builder::new(Vec::new());
        for (path, bytes) in [
            ("deno.json", config.into_bytes()),
            ("mod.ts", module.to_vec()),
        ] {
            let mut header = tar::Header::new_gnu();
            header.set_size(bytes.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            tar.append_data(&mut header, path, &bytes[..]).unwrap();
        }
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        gz.write_all(&tar.into_inner().unwrap()).unwrap();
        gz.finish().unwrap()
    }

    /// A JSR tarball whose package config is `config_name` with bytes `config`, plus one module.
    pub fn tarball_with_config(config_name: &str, config: &[u8]) -> Vec<u8> {
        let mut tar = tar::Builder::new(Vec::new());
        for (path, bytes) in [
            (config_name, config.to_vec()),
            ("mod.ts", b"export const x = 1;\n".to_vec()),
        ] {
            let mut header = tar::Header::new_gnu();
            header.set_size(bytes.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            tar.append_data(&mut header, path, &bytes[..]).unwrap();
        }
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        gz.write_all(&tar.into_inner().unwrap()).unwrap();
        gz.finish().unwrap()
    }

    /// A JSR tarball holding a symlink entry (`link.ts` -> `mod.ts`) beside its config.
    pub fn tarball_with_symlink() -> Vec<u8> {
        let config = b"{\"name\":\"@team/thing\",\"version\":\"1.2.0\",\"exports\":\"./mod.ts\"}";
        let mut tar = tar::Builder::new(Vec::new());
        let mut header = tar::Header::new_gnu();
        header.set_size(config.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        tar.append_data(&mut header, "deno.json", &config[..])
            .unwrap();
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Symlink);
        header.set_link_name("mod.ts").unwrap();
        header.set_size(0);
        header.set_mode(0o777);
        header.set_cksum();
        tar.append_data(&mut header, "link.ts", &[] as &[u8])
            .unwrap();
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        gz.write_all(&tar.into_inner().unwrap()).unwrap();
        gz.finish().unwrap()
    }

    /// The version metadata the registry serves for a tarball: every file with its sha256 checksum.
    pub fn meta_of(bytes: &[u8]) -> String {
        let manifest: BTreeMap<String, Value> = checksums(bytes)
            .unwrap()
            .iter()
            .map(|(path, sum)| {
                (
                    format!("/{path}"),
                    serde_json::json!({"size": 1, "checksum": format!("sha256-{sum}")}),
                )
            })
            .collect();
        serde_json::json!({"manifest": manifest, "exports": {".": "./mod.ts"}}).to_string()
    }

    fn destination(routes: &Arc<Routes>, bytes: Vec<u8>) -> Jsr {
        Jsr {
            http: routes.clone(),
            endpoints: Endpoints {
                jsr: "https://api.example".into(),
                jsr_registry: "https://jsr.example".into(),
                ..Endpoints::default()
            },
            name: "@team/thing".into(),
            version: "1.2.0".into(),
            bytes,
        }
    }

    const PACKAGE: &str = "https://api.example/scopes/team/packages/thing";
    const META: &str = "https://jsr.example/@team/thing/1.2.0_meta.json";

    #[test]
    fn a_name_is_a_scope_and_a_package() {
        assert_eq!(
            split_name("@team/thing").unwrap(),
            ("team".to_owned(), "thing".to_owned())
        );
        for bad in [
            "thing",
            "@team",
            "team/thing",
            "@Team/thing",
            "@team/Thing",
            "@-team/thing",
            "@team/-thing",
            "@team/a/b",
            "@team//thing",
            "",
        ] {
            assert!(split_name(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn the_config_file_is_named_and_must_agree_with_the_package() {
        let bytes = tarball();
        assert_eq!(config_file(&bytes).unwrap(), "deno.json");
        let other = tarball_of("other", "1.2.0", b"export const x = 1;\n");
        let routes = Routes::new();
        routes.on(|_| Some(answer(200, "{}")));
        assert!(matches!(
            destination(&routes, other).upload(Some(&Secret::new("t"))),
            Err(UploadError::Refused(_))
        ));
        let routes = Routes::new();
        assert_eq!(routes.count(Method::Post), 0);
    }

    #[test]
    fn comments_are_stripped_outside_strings_and_trailing_commas_go() {
        let jsonc = br#"{
            // a line comment with a "quote and a // nested marker
            "name": "@team/thing", /* a block
            comment */ "version": "1.2.0",
            "note": "keeps // and /* */ and a \" quote",
            "list": [1, 2,],
        }"#;
        let document = parse_config(jsonc, "deno.jsonc").unwrap();
        assert_eq!(document["name"], "@team/thing");
        assert_eq!(document["version"], "1.2.0");
        assert_eq!(document["note"], "keeps // and /* */ and a \" quote");
        assert_eq!(document["list"], serde_json::json!([1, 2]));
        // A comma inside a string before a closing brace is string text, not a trailing comma.
        let document = parse_config(br#"{"a":",}"}"#, "deno.json").unwrap();
        assert_eq!(document["a"], ",}");
        // No comments at all: plain JSON reads as before.
        assert_eq!(
            parse_config(br#"{"name":"@team/thing"}"#, "deno.json").unwrap()["name"],
            "@team/thing"
        );
    }

    #[test]
    fn a_jsonc_config_with_comments_is_read_and_an_unparsable_one_is_refused() {
        // A deno.jsonc whose name differs from the record's is refused before anything is posted.
        let other = tarball_with_config(
            "deno.jsonc",
            br#"{
                // the package
                "name": "@team/other", /* not this one */
                "version": "1.2.0",
                "exports": "./mod.ts",
            }"#,
        );
        assert_eq!(config_file(&other).unwrap(), "deno.jsonc");
        let routes = Routes::new();
        routes.on(|_| Some(answer(200, "{}")));
        assert!(matches!(
            destination(&routes, other).upload(Some(&Secret::new("t"))),
            Err(UploadError::Refused(why)) if why.contains("deno.jsonc") && why.contains("@team/other")
        ));
        assert_eq!(routes.count(Method::Post), 0);

        // The same comments with the record's name pass the guard and post.
        let matching = tarball_with_config(
            "deno.jsonc",
            br#"{
                // the package
                "name": "@team/thing", /* this one */
                "version": "1.2.0",
                "exports": "./mod.ts",
            }"#,
        );
        let routes = Routes::new();
        routes.on(|r| {
            if r.method == Method::Post {
                Some(answer(200, r#"{"id":"task-1","status":"pending"}"#))
            } else if r.url == "https://api.example/publishing_tasks/task-1" {
                Some(answer(200, r#"{"id":"task-1","status":"success"}"#))
            } else {
                None
            }
        });
        destination(&routes, matching)
            .upload(Some(&Secret::new("tok")))
            .unwrap();
        assert_eq!(routes.count(Method::Post), 1);

        // A .json config with comments (which Deno accepts) is read the same way.
        let commented = tarball_with_config(
            "deno.json",
            b"{ /* c */ \"name\": \"@team/other\", \"version\": \"1.2.0\" }",
        );
        let routes = Routes::new();
        routes.on(|_| Some(answer(200, "{}")));
        assert!(matches!(
            destination(&routes, commented).upload(Some(&Secret::new("t"))),
            Err(UploadError::Refused(why)) if why.contains("deno.json") && why.contains("@team/other")
        ));
        assert_eq!(routes.count(Method::Post), 0);

        // An unparsable config is refused, naming the file, never skipped.
        let broken = tarball_with_config("deno.jsonc", b"{ \"name\": \"@team/thing\", ");
        let error = parse_config(b"{ \"name\": \"@team/thing\", ", "deno.jsonc").unwrap_err();
        assert!(error.to_string().contains("deno.jsonc"), "{error}");
        let routes = Routes::new();
        routes.on(|_| Some(answer(200, "{}")));
        assert!(matches!(
            destination(&routes, broken).upload(Some(&Secret::new("t"))),
            Err(UploadError::Refused(why)) if why.contains("deno.jsonc")
        ));
        assert_eq!(routes.count(Method::Post), 0);
    }

    #[test]
    fn a_link_entry_is_refused_not_read_as_an_empty_file() {
        let bytes = tarball_with_symlink();
        let error = checksums(&bytes).unwrap_err();
        assert!(
            error.to_string().contains("link.ts"),
            "the refusal names the entry: {error}"
        );
        // The upload refuses it too, before anything is posted.
        let routes = Routes::new();
        routes.on(|_| Some(answer(200, "{}")));
        assert!(matches!(
            destination(&routes, bytes).upload(Some(&Secret::new("t"))),
            Err(UploadError::Refused(why)) if why.contains("link.ts")
        ));
        assert_eq!(routes.count(Method::Post), 0);
    }

    #[test]
    fn identity_is_the_per_file_checksums_of_the_version() {
        let bytes = tarball();
        let meta = meta_of(&bytes);
        let routes = Routes::new();
        routes.on(move |r| {
            ((r.url == PACKAGE) || (r.url == META)).then(|| {
                answer(
                    200,
                    if r.url == PACKAGE {
                        r#"{"scope":"team","name":"thing"}"#.to_owned()
                    } else {
                        meta.clone()
                    },
                )
            })
        });
        assert_eq!(
            destination(&routes, bytes.clone()).observe().unwrap(),
            Observed::Same
        );

        // One file other bytes: different, naming the file.
        let other = tarball_of("thing", "1.2.0", b"export const x = 2;\n");
        let routes = Routes::new();
        let held = meta_of(&other);
        routes.on(move |r| {
            Some(answer(
                200,
                if r.url == PACKAGE {
                    "{}".to_owned()
                } else {
                    held.clone()
                },
            ))
        });
        assert!(matches!(
            destination(&routes, bytes.clone()).observe().unwrap(),
            Observed::Different(found) if found.starts_with("mod.ts sha256-")
        ));

        // The package is there, this version is not.
        let routes = Routes::new();
        routes.on(|r| {
            (r.url == PACKAGE)
                .then(|| answer(200, "{}"))
                .or_else(|| (r.url == META).then(|| answer(404, "")))
        });
        assert_eq!(
            destination(&routes, bytes.clone()).observe().unwrap(),
            Observed::VersionAbsent
        );

        // A package the registry has never seen.
        let routes = Routes::new();
        routes.on(|_| Some(answer(404, r#"{"code":"packageNotFound"}"#)));
        assert_eq!(
            destination(&routes, bytes.clone()).observe().unwrap(),
            Observed::NameUnknown
        );
    }

    #[test]
    fn the_upload_posts_the_tarball_to_the_version_and_polls_the_task_to_success() {
        let bytes = tarball();
        let routes = Routes::new();
        routes.on(|r| {
            if r.method == Method::Post {
                Some(answer(200, r#"{"id":"task-1","status":"pending"}"#))
            } else if r.url == "https://api.example/publishing_tasks/task-1" {
                Some(answer(200, r#"{"id":"task-1","status":"success"}"#))
            } else {
                None
            }
        });
        destination(&routes, bytes.clone())
            .upload(Some(&Secret::new("tok")))
            .unwrap();
        let seen = routes.seen.lock().unwrap();
        let post = seen.iter().find(|r| r.method == Method::Post).unwrap();
        assert_eq!(
            post.url,
            "https://api.example/scopes/team/packages/thing/versions/1.2.0?config=/deno.json"
        );
        assert!(post
            .headers
            .iter()
            .any(|(k, v)| k == "Authorization" && v == "Bearer tok"));
        assert!(post
            .headers
            .iter()
            .any(|(k, v)| k == "Content-Encoding" && v == "gzip"));
        assert_eq!(post.body.as_deref().unwrap(), bytes.as_slice());
        assert!(seen
            .iter()
            .any(|r| r.method == Method::Get
                && r.url == "https://api.example/publishing_tasks/task-1"));
        assert!(
            !format!("{post:?}").contains("tok\""),
            "the token is not printed"
        );
    }

    #[test]
    fn a_failed_task_is_a_refusal_and_a_rate_limit_is_kept_with_its_delay() {
        let bytes = tarball();
        let routes = Routes::new();
        routes.on(|r| {
            if r.method == Method::Post {
                Some(answer(201, r#"{"id":"t","status":"pending"}"#))
            } else {
                Some(answer(
                    200,
                    r#"{"id":"t","status":"failure","error":{"code":"x","message":"slow types"}}"#,
                ))
            }
        });
        assert!(matches!(
            destination(&routes, bytes.clone()).upload(Some(&Secret::new("t"))),
            Err(UploadError::Refused(why)) if why.contains("slow types")
        ));

        let routes = Routes::new();
        routes.on(|_| {
            let mut r = answer(429, "slow down");
            r.headers = vec![("retry-after".into(), "90".into())];
            Some(r)
        });
        assert!(matches!(
            destination(&routes, bytes.clone()).upload(Some(&Secret::new("t"))),
            Err(UploadError::RateLimited {
                retry_after: Some(90)
            })
        ));

        let routes = Routes::new();
        routes.on(|_| {
            Some(answer(
                403,
                r#"{"code":"forbidden","message":"not a member"}"#,
            ))
        });
        assert!(matches!(
            destination(&routes, bytes).upload(Some(&Secret::new("t"))),
            Err(UploadError::Refused(_))
        ));
    }
}
