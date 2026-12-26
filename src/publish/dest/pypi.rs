//! PyPI: each file of the release (the sdist and the wheels), uploaded as it is.
//!
//! The upload interface is the legacy form post (`:action=file_upload`) with the file and the core metadata the package
//! carries (a wheel's `METADATA`, an sdist's `PKG-INFO`), as `twine` and `uv publish` send it. One destination per file, so that
//! a sdist that went up and a wheel that did not is a state the next run completes. Identity: the file's `digests.sha256`.
use super::super::engine::{Destination, Observed, UploadError};
use super::super::secret::{Secret, PYPI};
use super::{get, rejection, unverifiable, upload_exchange, Endpoints};
use crate::worker::pack::sha256_hex;
use crate::{Error, Result};
use cidf::http::{Http, Method, Request};
use cidf::url::base64;
use std::io::{Cursor, Read};
use std::sync::Arc;

pub struct Pypi {
    pub http: Arc<dyn Http>,
    pub endpoints: Endpoints,
    /// The project's name as the release names it.
    pub name: String,
    pub version: String,
    pub file: String,
    pub bytes: Vec<u8>,
}

/// The core metadata of a file: the headers, in order, and the body (the long description).
pub struct Core {
    pub headers: Vec<(String, String)>,
    pub body: String,
}

fn parse_core(text: &str) -> Core {
    let (head, body) = match text.split_once("\n\n") {
        Some((head, body)) => (head, body.to_owned()),
        None => (text, String::new()),
    };
    let mut headers: Vec<(String, String)> = Vec::new();
    for line in head.lines() {
        if line.starts_with(' ') || line.starts_with('\t') {
            // A continuation line belongs to the header before it.
            if let Some(last) = headers.last_mut() {
                last.1.push('\n');
                last.1.push_str(line.trim_start());
            }
        } else if let Some((key, value)) = line.split_once(':') {
            headers.push((key.trim().to_owned(), value.trim().to_owned()));
        }
    }
    Core { headers, body }
}

/// The core metadata of a wheel or an sdist.
pub fn core_of(file: &str, bytes: &[u8]) -> Result<Core> {
    if file.ends_with(".whl") {
        let mut archive = zip::ZipArchive::new(Cursor::new(bytes))
            .map_err(|e| Error::Refused(format!("{file} is not a wheel (a zip): {e}")))?;
        for index in 0..archive.len() {
            let mut entry = archive
                .by_index(index)
                .map_err(|e| Error::Refused(format!("{file}: {e}")))?;
            let name = String::from_utf8_lossy(entry.name_raw()).into_owned();
            if name.ends_with(".dist-info/METADATA") && name.matches('/').count() == 1 {
                let mut text = String::new();
                entry.read_to_string(&mut text)?;
                return Ok(parse_core(&text));
            }
        }
        Err(Error::Refused(format!(
            "{file} holds no .dist-info/METADATA"
        )))
    } else if file.ends_with(".tar.gz") {
        let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(bytes));
        for item in archive
            .entries()
            .map_err(|e| Error::Refused(format!("{file} is not a gzipped tar: {e}")))?
        {
            let mut item = item.map_err(|e| Error::Refused(format!("{file}: {e}")))?;
            let path = item
                .path()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default();
            if path.ends_with("/PKG-INFO") && path.matches('/').count() == 1 {
                let mut text = String::new();
                item.read_to_string(&mut text)?;
                return Ok(parse_core(&text));
            }
        }
        Err(Error::Refused(format!("{file} holds no PKG-INFO")))
    } else {
        Err(Error::Refused(format!(
            "{file} is neither a wheel nor an sdist (.tar.gz)"
        )))
    }
}

/// `Foo_Bar`, `foo-bar` and `foo.bar` are one project.
pub fn normalize(name: &str) -> String {
    let mut out = String::new();
    let mut separator = false;
    for c in name.chars() {
        if matches!(c, '-' | '_' | '.') {
            separator = true;
        } else {
            if separator && !out.is_empty() {
                out.push('-');
            }
            separator = false;
            out.push(c.to_ascii_lowercase());
        }
    }
    out
}

/// The form fields of the upload, in the order they are sent.
pub fn fields(
    name: &str,
    version: &str,
    file: &str,
    bytes: &[u8],
) -> Result<Vec<(String, String)>> {
    let core = core_of(file, bytes)?;
    let value = |key: &str| {
        core.headers
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.clone())
    };
    if normalize(&value("Name").unwrap_or_default()) != normalize(name)
        || value("Version").as_deref() != Some(version)
    {
        return Err(Error::Refused(format!(
            "{file} is {} {}, not {name} {version}",
            value("Name").unwrap_or_default(),
            value("Version").unwrap_or_default()
        )));
    }
    let wheel = file.ends_with(".whl");
    let mut out = vec![
        (":action".to_owned(), "file_upload".to_owned()),
        ("protocol_version".to_owned(), "1".to_owned()),
        (
            "metadata_version".to_owned(),
            value("Metadata-Version").unwrap_or_else(|| "2.1".into()),
        ),
        ("name".to_owned(), value("Name").unwrap_or_default()),
        ("version".to_owned(), version.to_owned()),
        (
            "filetype".to_owned(),
            if wheel { "bdist_wheel" } else { "sdist" }.to_owned(),
        ),
        (
            "pyversion".to_owned(),
            if wheel {
                // name-version-pytag-abitag-platform.whl
                let parts: Vec<&str> = file.trim_end_matches(".whl").split('-').collect();
                parts
                    .get(parts.len().wrapping_sub(3))
                    .copied()
                    .unwrap_or("py3")
                    .to_owned()
            } else {
                "source".to_owned()
            },
        ),
        ("sha256_digest".to_owned(), sha256_hex(bytes)),
    ];
    for (key, v) in &core.headers {
        let field = match key.as_str() {
            "Metadata-Version" | "Name" | "Version" => continue,
            "Classifier" => "classifiers".to_owned(),
            "Project-URL" => "project_urls".to_owned(),
            other => other.to_ascii_lowercase().replace('-', "_"),
        };
        out.push((field, v.clone()));
    }
    if !core.body.trim().is_empty() {
        out.push(("description".to_owned(), core.body.clone()));
    }
    Ok(out)
}

/// A `multipart/form-data` body: the text fields, then the file as `content`.
pub fn multipart(fields: &[(String, String)], file: &str, bytes: &[u8]) -> (String, Vec<u8>) {
    let boundary = format!("----cidr{}", &sha256_hex(bytes)[..24]);
    let mut body = Vec::new();
    for (key, value) in fields {
        body.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"{key}\"\r\n\r\n{value}\r\n"
            )
            .as_bytes(),
        );
    }
    body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"content\"; filename=\"{file}\"\r\nContent-Type: application/octet-stream\r\n\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(bytes);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    (format!("multipart/form-data; boundary={boundary}"), body)
}

impl Destination for Pypi {
    fn id(&self) -> String {
        format!("pypi:{}:{}", normalize(&self.name), self.file)
    }
    fn registry(&self) -> &str {
        "pypi"
    }
    fn credential(&self) -> Option<&'static str> {
        Some(PYPI)
    }
    fn name(&self) -> String {
        self.name.clone()
    }
    fn version(&self) -> String {
        self.version.clone()
    }
    fn expected(&self) -> String {
        format!("sha256:{}", sha256_hex(&self.bytes))
    }

    fn observe(&self) -> Result<Observed> {
        let url = format!(
            "{}/pypi/{}/json",
            self.endpoints.pypi.trim_end_matches('/'),
            normalize(&self.name)
        );
        let answer = get(&*self.http, &url, &[("Accept", "application/json".into())])?;
        match answer.status {
            404 => return Ok(Observed::NameUnknown),
            200 => {}
            other => return Ok(unverifiable(format!("the index answered {other}"))),
        }
        let Ok(document) = answer.json() else {
            return Ok(unverifiable("the answer is not JSON"));
        };
        let files = document["releases"][&self.version]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let Some(held) = files
            .iter()
            .find(|f| f["filename"].as_str() == Some(&self.file))
        else {
            return Ok(Observed::VersionAbsent);
        };
        Ok(
            match held
                .pointer("/digests/sha256")
                .and_then(serde_json::Value::as_str)
            {
                Some(sum) if sum == sha256_hex(&self.bytes) => Observed::Same,
                Some(sum) => Observed::Different(format!("sha256:{sum}")),
                None => unverifiable("the file shows no sha256"),
            },
        )
    }

    fn upload(&self, secret: Option<&Secret>) -> std::result::Result<(), UploadError> {
        let secret = secret.ok_or_else(|| UploadError::Refused("no credential".into()))?;
        let form = fields(&self.name, &self.version, &self.file, &self.bytes)
            .map_err(|e| UploadError::Refused(e.to_string()))?;
        let (content_type, body) = multipart(&form, &self.file, &self.bytes);
        let request = Request::new(Method::Post, self.endpoints.pypi_upload.clone())
            .header("User-Agent", super::USER_AGENT)
            .header(
                "Authorization",
                format!(
                    "Basic {}",
                    base64(format!("__token__:{}", secret.expose()).as_bytes())
                ),
            )
            .bytes(&content_type, body);
        let answer = upload_exchange(&*self.http, &request)?;
        if answer.status == 200 {
            Ok(())
        } else {
            Err(rejection(&answer))
        }
    }
}

#[cfg(test)]
pub mod tests {
    use super::super::fake::{answer, Routes};
    use super::*;
    use std::io::Write;

    const METADATA: &str = "Metadata-Version: 2.1\nName: Foo_Bar\nVersion: 1.2.0\nSummary: A thing\nAuthor: A B\nRequires-Python: >=3.9\nClassifier: License :: OSI Approved :: MIT License\nClassifier: Programming Language :: Python :: 3\nRequires-Dist: requests (>=2)\nProject-URL: Source, https://example.org/src\nDescription-Content-Type: text/markdown\n\n# Foo bar\n\nLong text.\n";

    pub fn wheel(name: &str, version: &str) -> (String, Vec<u8>) {
        let file = format!("foo_bar-{version}-py3-none-any.whl");
        let mut out = Cursor::new(Vec::new());
        {
            let mut zip = zip::ZipWriter::new(&mut out);
            let options = zip::write::SimpleFileOptions::default();
            zip.start_file(format!("foo_bar-{version}.dist-info/METADATA"), options)
                .unwrap();
            zip.write_all(
                METADATA
                    .replace("1.2.0", version)
                    .replace("Foo_Bar", name)
                    .as_bytes(),
            )
            .unwrap();
            zip.start_file("foo_bar/__init__.py", options).unwrap();
            zip.write_all(b"x = 1\n").unwrap();
            zip.finish().unwrap();
        }
        (file, out.into_inner())
    }

    pub fn sdist(version: &str) -> (String, Vec<u8>) {
        let file = format!("foo_bar-{version}.tar.gz");
        let mut tar = tar::Builder::new(Vec::new());
        let text = METADATA.replace("1.2.0", version);
        let mut header = tar::Header::new_gnu();
        header.set_size(text.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        tar.append_data(
            &mut header,
            format!("foo_bar-{version}/PKG-INFO"),
            text.as_bytes(),
        )
        .unwrap();
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        gz.write_all(&tar.into_inner().unwrap()).unwrap();
        (file, gz.finish().unwrap())
    }

    fn destination(routes: &Arc<Routes>, file: &str, bytes: Vec<u8>) -> Pypi {
        Pypi {
            http: routes.clone(),
            endpoints: Endpoints {
                pypi: "https://pypi.example".into(),
                pypi_upload: "https://upload.example/legacy/".into(),
                ..Endpoints::default()
            },
            name: "foo-bar".into(),
            version: "1.2.0".into(),
            file: file.into(),
            bytes,
        }
    }

    #[test]
    fn project_names_are_normalized() {
        assert_eq!(normalize("Foo_Bar"), "foo-bar");
        assert_eq!(normalize("foo.bar--baz"), "foo-bar-baz");
    }

    #[test]
    fn the_fields_are_the_core_metadata_of_the_wheel_and_the_sdist() {
        let (file, bytes) = wheel("Foo_Bar", "1.2.0");
        let form = fields("foo-bar", "1.2.0", &file, &bytes).unwrap();
        let get = |key: &str| -> Vec<&str> {
            form.iter()
                .filter(|(k, _)| k == key)
                .map(|(_, v)| v.as_str())
                .collect()
        };
        assert_eq!(get(":action"), vec!["file_upload"]);
        assert_eq!(get("filetype"), vec!["bdist_wheel"]);
        assert_eq!(get("pyversion"), vec!["py3"]);
        assert_eq!(get("sha256_digest"), vec![sha256_hex(&bytes)]);
        assert_eq!(get("classifiers").len(), 2);
        assert_eq!(
            get("requires_dist"),
            vec!["requires (>=2)".replace("requires", "requests")]
        );
        assert_eq!(get("project_urls"), vec!["Source, https://example.org/src"]);
        assert_eq!(get("requires_python"), vec![">=3.9"]);
        assert_eq!(get("description_content_type"), vec!["text/markdown"]);
        assert!(get("description")[0].contains("Long text."));
        assert!(get("name") == vec!["Foo_Bar"] && get("version") == vec!["1.2.0"]);
        let (file, bytes) = sdist("1.2.0");
        let form = fields("foo-bar", "1.2.0", &file, &bytes).unwrap();
        assert!(
            form.contains(&("filetype".into(), "sdist".into()))
                && form.contains(&("pyversion".into(), "source".into()))
        );
        // A file of another project or version is refused, and so is a file that is neither.
        assert!(fields("other", "1.2.0", &file, &bytes).is_err());
        assert!(fields("foo-bar", "9.9.9", &file, &bytes).is_err());
        assert!(fields("foo-bar", "1.2.0", "x.txt", b"x").is_err());
    }

    #[test]
    fn the_multipart_body_holds_the_fields_and_the_files_exact_bytes() {
        let (file, bytes) = wheel("Foo_Bar", "1.2.0");
        let form = fields("foo-bar", "1.2.0", &file, &bytes).unwrap();
        let (content_type, body) = multipart(&form, &file, &bytes);
        let boundary = content_type.split("boundary=").nth(1).unwrap().to_owned();
        let text = String::from_utf8_lossy(&body).into_owned();
        assert!(text.contains("name=\":action\"\r\n\r\nfile_upload\r\n"));
        assert!(text.contains(&format!("name=\"content\"; filename=\"{file}\"")));
        assert!(text.ends_with(&format!("\r\n--{boundary}--\r\n")));
        assert!(body.windows(bytes.len()).any(|w| w == bytes.as_slice()));
    }

    #[test]
    fn identity_is_the_files_sha256_and_a_missing_file_is_a_version_absent() {
        let (file, bytes) = wheel("Foo_Bar", "1.2.0");
        let held = |filename: &str, sha: &str| {
            json!({"releases": {"1.2.0": [{"filename": filename, "digests": {"sha256": sha}}]}})
                .to_string()
        };
        use serde_json::json;
        let routes = Routes::new();
        let same = held(&file, &sha256_hex(&bytes));
        routes.on(move |r| {
            (r.url == "https://pypi.example/pypi/foo-bar/json").then(|| answer(200, same.clone()))
        });
        assert_eq!(
            destination(&routes, &file, bytes.clone())
                .observe()
                .unwrap(),
            Observed::Same
        );
        let routes = Routes::new();
        let other = held(&file, &"0".repeat(64));
        routes.on(move |_| Some(answer(200, other.clone())));
        assert!(matches!(
            destination(&routes, &file, bytes.clone())
                .observe()
                .unwrap(),
            Observed::Different(_)
        ));
        // The sdist is there and the wheel is not: this file is absent, the other is not our business.
        let routes = Routes::new();
        let only_sdist = held("foo_bar-1.2.0.tar.gz", &"1".repeat(64));
        routes.on(move |_| Some(answer(200, only_sdist.clone())));
        assert_eq!(
            destination(&routes, &file, bytes.clone())
                .observe()
                .unwrap(),
            Observed::VersionAbsent
        );
        let routes = Routes::new();
        routes.on(|_| Some(answer(404, "")));
        assert_eq!(
            destination(&routes, &file, bytes).observe().unwrap(),
            Observed::NameUnknown
        );
    }

    #[test]
    fn the_upload_is_a_form_post_with_basic_auth_of_the_token() {
        let (file, bytes) = wheel("Foo_Bar", "1.2.0");
        let routes = Routes::new();
        routes.on(|r| (r.method == Method::Post).then(|| answer(200, "OK")));
        destination(&routes, &file, bytes)
            .upload(Some(&Secret::new("pypi-tok")))
            .unwrap();
        let seen = routes.seen.lock().unwrap();
        assert_eq!(seen[0].url, "https://upload.example/legacy/");
        let auth = seen[0]
            .headers
            .iter()
            .find(|(k, _)| k == "Authorization")
            .unwrap()
            .1
            .clone();
        assert_eq!(auth, format!("Basic {}", base64(b"__token__:pypi-tok")));
        assert!(seen[0]
            .headers
            .iter()
            .any(|(k, v)| k == "Content-Type" && v.starts_with("multipart/form-data; boundary=")));
    }

    #[test]
    fn a_rate_limit_is_deferred_and_a_refusal_fails() {
        let (file, bytes) = wheel("Foo_Bar", "1.2.0");
        let routes = Routes::new();
        routes.on(|_| {
            let mut r = answer(429, "slow down");
            r.headers = vec![("retry-after".into(), "600".into())];
            Some(r)
        });
        assert!(matches!(
            destination(&routes, &file, bytes.clone()).upload(Some(&Secret::new("t"))),
            Err(UploadError::RateLimited {
                retry_after: Some(600)
            })
        ));
        let routes = Routes::new();
        routes.on(|_| Some(answer(400, "File already exists")));
        assert!(matches!(
            destination(&routes, &file, bytes).upload(Some(&Secret::new("t"))),
            Err(UploadError::Refused(_))
        ));
    }
}
