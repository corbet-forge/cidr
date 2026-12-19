//! Debian packages: the release's `.deb`, uploaded to the forge's own Debian package registry.
//!
//! `PUT <forge>/api/packages/<owner>/debian/pool/<distribution>/<component>/upload` takes the file as it is; the same registry
//! serves it back at `.../pool/<distribution>/<component>/<name>/<version>/<architecture>`, which is the identity read: the
//! served bytes are the release's.
use super::super::engine::{Destination, Observed, UploadError};
use super::super::secret::{Secret, DEB_WRITE};
use super::{get, rejection, unverifiable, upload_exchange};
use crate::worker::pack::sha256_hex;
use crate::{Error, Result};
use cidf::http::{Http, Method, Request};
use std::sync::Arc;

pub struct Deb {
    pub http: Arc<dyn Http>,
    /// The forge's web address.
    pub forge: String,
    pub owner: String,
    pub distribution: String,
    pub component: String,
    pub name: String,
    pub version: String,
    pub architecture: String,
    pub file: String,
    pub bytes: Vec<u8>,
}

/// One part of a Debian file name that goes into an address: letters and digits first, then those and `extra`, nothing that is
/// syntax for a path, a query or a shell.
fn plain_part(part: &str, extra: &[u8]) -> bool {
    part.bytes()
        .next()
        .is_some_and(|b| b.is_ascii_alphanumeric())
        && part
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || extra.contains(&b))
}

/// `<name>_<version>_<architecture>.deb`.
pub fn parse_file_name(file: &str) -> Result<(String, String, String)> {
    let stem = file
        .strip_suffix(".deb")
        .ok_or_else(|| Error::Refused(format!("{file} is not a .deb")))?;
    let mut parts = stem.split('_');
    match (parts.next(), parts.next(), parts.next(), parts.next()) {
        (Some(name), Some(version), Some(architecture), None)
            if plain_part(name, b"+.-")
                && plain_part(version, b"+.~-")
                && plain_part(architecture, b"-") =>
        {
            Ok((name.to_owned(), version.to_owned(), architecture.to_owned()))
        }
        _ => Err(Error::Refused(format!(
            "{file} is not named <name>_<version>_<architecture>.deb"
        ))),
    }
}

impl Deb {
    fn pool(&self) -> String {
        format!(
            "{}/api/packages/{}/debian/pool/{}/{}",
            self.forge.trim_end_matches('/'),
            self.owner,
            self.distribution,
            self.component
        )
    }
}

impl Destination for Deb {
    fn id(&self) -> String {
        format!("deb:{}:{}", self.name, self.architecture)
    }
    fn registry(&self) -> &str {
        "deb"
    }
    fn credential(&self) -> Option<&'static str> {
        Some(DEB_WRITE)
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
            "{}/{}/{}/{}",
            self.pool(),
            self.name,
            self.version,
            self.architecture
        );
        let answer = get(&*self.http, &url, &[])?;
        Ok(match answer.status {
            200 if answer.body == self.bytes => Observed::Same,
            200 => Observed::Different(format!("sha256:{}", sha256_hex(&answer.body))),
            404 => Observed::VersionAbsent,
            other => unverifiable(format!("the registry answered {other}")),
        })
    }

    fn upload(&self, secret: Option<&Secret>) -> std::result::Result<(), UploadError> {
        let secret = secret.ok_or_else(|| UploadError::Refused("no credential".into()))?;
        let request = Request::new(Method::Put, format!("{}/upload", self.pool()))
            .header("User-Agent", super::USER_AGENT)
            .header("Authorization", format!("token {}", secret.expose()))
            .bytes("application/vnd.debian.binary-package", self.bytes.clone());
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

    fn destination(routes: &Arc<Routes>, bytes: &[u8]) -> Deb {
        Deb {
            http: routes.clone(),
            forge: "https://forge.example/".into(),
            owner: "team".into(),
            distribution: "stable".into(),
            component: "main".into(),
            name: "thing".into(),
            version: "1.2.0".into(),
            architecture: "amd64".into(),
            file: "thing_1.2.0_amd64.deb".into(),
            bytes: bytes.to_vec(),
        }
    }

    #[test]
    fn the_file_name_gives_name_version_and_architecture() {
        assert_eq!(
            parse_file_name("thing_1.2.0_amd64.deb").unwrap(),
            ("thing".into(), "1.2.0".into(), "amd64".into())
        );
        for bad in [
            "thing.deb",
            "thing_1.2.0.deb",
            "a_b_c_d.deb",
            "thing_1_amd64.rpm",
            "_1_a.deb",
        ] {
            assert!(parse_file_name(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_file_name_that_is_not_plain_never_reaches_an_address() {
        assert_eq!(
            parse_file_name("thing_1.2.0-1_amd64.deb").unwrap(),
            ("thing".to_owned(), "1.2.0-1".to_owned(), "amd64".to_owned())
        );
        assert!(parse_file_name("thing_1.2.0~rc1_amd64.deb").is_ok());
        for bad in [
            "../thing_1.2.0_amd64.deb",
            "th/ing_1.2.0_amd64.deb",
            "thing_1.2.0/../x_amd64.deb",
            "thing_1.2.0_amd64?x.deb",
            "thing_1.2.0_am d64.deb",
            "-thing_1.2.0_amd64.deb",
            "thing__amd64.deb",
            "thing_1.2.0_amd64",
        ] {
            assert!(parse_file_name(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn identity_is_the_served_file() {
        let url =
            "https://forge.example/api/packages/team/debian/pool/stable/main/thing/1.2.0/amd64";
        let routes = Routes::new();
        routes.on(move |r| (r.url == url).then(|| answer(200, b"DEB".to_vec())));
        assert_eq!(
            destination(&routes, b"DEB").observe().unwrap(),
            Observed::Same
        );
        assert!(matches!(
            destination(&routes, b"OTHER").observe().unwrap(),
            Observed::Different(_)
        ));
        let routes = Routes::new();
        routes.on(|_| Some(answer(404, "")));
        assert_eq!(
            destination(&routes, b"DEB").observe().unwrap(),
            Observed::VersionAbsent
        );
        let routes = Routes::new();
        routes.on(|_| Some(answer(401, "")));
        assert!(matches!(
            destination(&routes, b"DEB").observe().unwrap(),
            Observed::Unverifiable(_)
        ));
    }

    #[test]
    fn the_upload_is_a_put_of_the_file_with_the_token() {
        let routes = Routes::new();
        routes.on(|r| (r.method == Method::Put).then(|| answer(201, "")));
        destination(&routes, b"DEB")
            .upload(Some(&Secret::new("tok")))
            .unwrap();
        let seen = routes.seen.lock().unwrap();
        assert_eq!(
            seen[0].url,
            "https://forge.example/api/packages/team/debian/pool/stable/main/upload"
        );
        assert_eq!(seen[0].body.as_deref(), Some(&b"DEB"[..]));
        assert!(seen[0]
            .headers
            .iter()
            .any(|(k, v)| k == "Authorization" && v == "token tok"));
        // A version the registry has: refused, never overwritten.
        let routes = Routes::new();
        routes.on(|_| Some(answer(409, "exists")));
        assert!(matches!(
            destination(&routes, b"DEB").upload(Some(&Secret::new("t"))),
            Err(UploadError::Refused(_))
        ));
    }
}
