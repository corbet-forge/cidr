//! The `generic` channel: the release's own files in the forge's generic package registry, where a program or a machine
//! fetches them without a login (`GET <forge>/api/packages/<owner>/generic/<program>/<version>/<file>`).
//!
//! One destination per file. What the registry holds is read without any credential, so a file is complete only when an
//! anonymous reader gets exactly the release's bytes; the registry never replaces a file (409), and other bytes under the
//! name stop the destination.

use super::{get, rejection, upload_exchange, Arc};
use crate::publish::engine::{Destination, Observed, UploadError};
use crate::publish::secret::{Secret, FORGE_WRITE};
use crate::worker::pack::sha256_hex;
use crate::{Error, Result};
use cidf::http::{Http, Method, Request};

pub struct Generic {
    http: Arc<dyn Http>,
    url: String,
    package: String,
    version: String,
    file: String,
    bytes: Vec<u8>,
}

impl Generic {
    /// One file of `package` at `version` under `owner`. Every part must be a plain path segment.
    pub fn new(
        http: Arc<dyn Http>,
        forge: &str,
        owner: &str,
        package: &str,
        version: &str,
        file: &str,
        bytes: Vec<u8>,
    ) -> Result<Generic> {
        let named = cidf::PackageFile::new(owner, package, version, file)
            .map_err(|err| Error::Refused(format!("package file name: {err}")))?;
        Ok(Generic {
            http,
            url: format!(
                "{}/api/packages/{}/generic/{}/{}/{}",
                forge.trim_end_matches('/'),
                named.owner,
                named.package,
                named.version,
                named.file
            ),
            package: named.package,
            version: named.version,
            file: named.file,
            bytes,
        })
    }
}

impl Destination for Generic {
    fn id(&self) -> String {
        format!("generic:{}:{}", self.package, self.file)
    }
    fn registry(&self) -> &str {
        "generic"
    }
    fn credential(&self) -> Option<&'static str> {
        Some(FORGE_WRITE)
    }
    fn name(&self) -> String {
        self.package.clone()
    }
    fn version(&self) -> String {
        self.version.clone()
    }
    fn expected(&self) -> String {
        format!("sha256:{}", sha256_hex(&self.bytes))
    }

    fn observe(&self) -> Result<Observed> {
        let answer = get(&*self.http, &self.url, &[])?;
        Ok(match answer.status {
            200 if answer.body == self.bytes => Observed::Same,
            200 => Observed::Different(format!("sha256:{}", sha256_hex(&answer.body))),
            404 => Observed::VersionAbsent,
            other => super::unverifiable(format!(
                "the registry answered {other} to a reader without a login"
            )),
        })
    }

    fn upload(&self, secret: Option<&Secret>) -> std::result::Result<(), UploadError> {
        let secret = secret.ok_or_else(|| UploadError::Refused("no credential".into()))?;
        let request = Request::new(Method::Put, self.url.clone())
            .header("User-Agent", super::USER_AGENT)
            .header("Authorization", format!("token {}", secret.expose()))
            .bytes("application/octet-stream", self.bytes.clone());
        let answer = upload_exchange(&*self.http, &request)?;
        if matches!(answer.status, 200 | 201) {
            Ok(())
        } else {
            Err(rejection(&answer))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::fake::{answer, Routes};
    use super::*;

    const URL: &str = "https://forge.example/api/packages/team/generic/thing/1.2.0/thing-v1.2.0";

    fn destination(routes: &Arc<Routes>, bytes: &[u8]) -> Generic {
        Generic::new(
            routes.clone(),
            "https://forge.example/",
            "team",
            "thing",
            "1.2.0",
            "thing-v1.2.0",
            bytes.to_vec(),
        )
        .unwrap()
    }

    #[test]
    fn identity_is_the_file_an_anonymous_reader_gets() {
        let routes = Routes::new();
        routes.on(|r| {
            (r.url == URL && !r.headers.iter().any(|(k, _)| k == "Authorization"))
                .then(|| answer(200, b"BIN".to_vec()))
        });
        assert_eq!(
            destination(&routes, b"BIN").observe().unwrap(),
            Observed::Same
        );
        assert!(matches!(
            destination(&routes, b"OTHER").observe().unwrap(),
            Observed::Different(_)
        ));
        let routes = Routes::new();
        routes.on(|_| Some(answer(404, "")));
        assert_eq!(
            destination(&routes, b"BIN").observe().unwrap(),
            Observed::VersionAbsent
        );
        let routes = Routes::new();
        routes.on(|_| Some(answer(401, "")));
        assert!(matches!(
            destination(&routes, b"BIN").observe().unwrap(),
            Observed::Unverifiable(_)
        ));
    }

    #[test]
    fn the_upload_is_a_put_with_the_token_and_a_held_file_is_never_replaced() {
        let routes = Routes::new();
        routes.on(|r| (r.method == Method::Put && r.url == URL).then(|| answer(201, "")));
        destination(&routes, b"BIN")
            .upload(Some(&Secret::new("tok")))
            .unwrap();
        let seen = routes.seen.lock().unwrap();
        assert_eq!(seen[0].body.as_deref(), Some(&b"BIN"[..]));
        assert!(seen[0]
            .headers
            .iter()
            .any(|(k, v)| k == "Authorization" && v == "token tok"));
        let routes = Routes::new();
        routes.on(|_| Some(answer(409, "exists")));
        assert!(matches!(
            destination(&routes, b"BIN").upload(Some(&Secret::new("t"))),
            Err(UploadError::Refused(_))
        ));
    }

    #[test]
    fn a_name_that_is_not_plain_never_reaches_an_address() {
        for bad in ["../x", "a/b", ".hidden", "a?b", ""] {
            let made = Generic::new(
                Routes::new(),
                "https://forge.example",
                "team",
                "thing",
                "1.2.0",
                bad,
                Vec::new(),
            );
            assert!(made.is_err(), "{bad:?}");
        }
    }
}
