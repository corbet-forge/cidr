//! The destinations: one implementation per channel, over `cidf::http::Http` so that tests run against fakes.
//!
//! Each destination uploads the asset it was handed, byte for byte, with the registry's own HTTP interface (never a tool that
//! repackages), and reads back what the registry holds to compare it with the digest of the verified release record.
pub mod aur;
pub mod crates;
pub mod deb;
pub mod generic;
pub mod image;
pub mod jsr;
pub mod npm;
pub mod pypi;
pub mod tap;

use super::engine::{Observed, UploadError};
use crate::Error;
use cidf::http::{Http, Method, Request, Response};
use cidf::{Error as ForgeError, TransportKind};

pub use std::sync::Arc;

/// The endpoints of the registries (the defaults are the public ones; the tests and a mirror override them).
#[derive(Debug, Clone)]
pub struct Endpoints {
    pub crates_index: String,
    pub crates_api: String,
    pub npm: String,
    pub jsr: String,
    pub jsr_registry: String,
    pub pypi: String,
    pub pypi_upload: String,
    pub aur_rpc: String,
    /// Where the AUR's repositories are read (anonymous) and pushed (ssh).
    pub aur_read: String,
    pub aur_push: String,
}

impl Default for Endpoints {
    fn default() -> Self {
        Endpoints {
            crates_index: "https://index.crates.io".into(),
            crates_api: "https://crates.io".into(),
            npm: "https://registry.npmjs.org".into(),
            jsr: "https://api.jsr.io".into(),
            jsr_registry: "https://jsr.io".into(),
            pypi: "https://pypi.org".into(),
            pypi_upload: "https://upload.pypi.org/legacy/".into(),
            aur_rpc: "https://aur.archlinux.org/rpc/v5".into(),
            aur_read: "https://aur.archlinux.org".into(),
            aur_push: "ssh://aur@aur.archlinux.org".into(),
        }
    }
}

pub const USER_AGENT: &str = concat!("cidr/", env!("CARGO_PKG_VERSION"), " (release publisher)");

/// A GET with the headers of the destination.
pub fn get(http: &dyn Http, url: &str, headers: &[(&str, String)]) -> Result<Response, Error> {
    let mut request = Request::new(Method::Get, url).header("User-Agent", USER_AGENT);
    for (name, value) in headers {
        request = request.header(name, value.clone());
    }
    http.send(&request)
        .map_err(|error| Error::Failed(format!("GET {url}: {error}")))
}

/// What a failed exchange of an upload means: a refusal that never left (a connection that was not made) is a refusal, anything
/// that may have reached the registry is an outcome nobody knows.
pub fn upload_exchange(http: &dyn Http, request: &Request) -> Result<Response, UploadError> {
    http.send(request).map_err(upload_error)
}

/// The same judgement for a failed exchange made another way (a client that logs in by itself).
pub fn upload_error(error: ForgeError) -> UploadError {
    match error {
        ForgeError::Transport {
            kind: TransportKind::Connect | TransportKind::Certificate | TransportKind::Limit,
            detail,
        } => UploadError::Refused(format!("the request was not made: {detail}")),
        other => UploadError::Unknown(other.to_string()),
    }
}

/// The seconds a `Retry-After` header asks for.
pub fn retry_after(response: &Response) -> Option<u64> {
    response
        .header("retry-after")
        .and_then(|value| value.trim().parse().ok())
}

/// A registry's answer to an upload as an upload error, for what is not a success.
pub fn rejection(response: &Response) -> UploadError {
    if response.status == 429 {
        return UploadError::RateLimited {
            retry_after: retry_after(response),
        };
    }
    if response.status >= 500 {
        // The registry may have applied it before it failed.
        return UploadError::Unknown(format!(
            "answered {}: {}",
            response.status,
            response.excerpt()
        ));
    }
    UploadError::Refused(format!(
        "answered {}: {}",
        response.status,
        response.excerpt()
    ))
}

/// An unreadable answer is not an identity.
pub fn unverifiable(why: impl Into<String>) -> Observed {
    Observed::Unverifiable(why.into())
}

#[cfg(test)]
pub mod fake {
    use super::*;
    use std::sync::Mutex;

    type Handler = Box<dyn Fn(&Request) -> Option<Response> + Send + Sync>;

    /// A transport that answers from handlers (the first that knows the request) and keeps the requests.
    pub struct Routes {
        handlers: Mutex<Vec<Handler>>,
        pub seen: Mutex<Vec<Request>>,
    }

    impl Routes {
        pub fn new() -> Arc<Routes> {
            Arc::new(Routes {
                handlers: Mutex::new(Vec::new()),
                seen: Mutex::new(Vec::new()),
            })
        }

        pub fn on(&self, handler: impl Fn(&Request) -> Option<Response> + Send + Sync + 'static) {
            self.handlers.lock().unwrap().push(Box::new(handler));
        }

        pub fn count(&self, method: Method) -> usize {
            self.seen
                .lock()
                .unwrap()
                .iter()
                .filter(|r| r.method == method)
                .count()
        }
    }

    pub fn answer(status: u16, body: impl Into<Vec<u8>>) -> Response {
        Response {
            status,
            headers: Vec::new(),
            body: body.into(),
            url: String::new(),
        }
    }

    impl Http for Routes {
        fn send(&self, request: &Request) -> cidf::Result<Response> {
            self.seen.lock().unwrap().push(request.clone());
            for handler in self.handlers.lock().unwrap().iter() {
                if let Some(response) = handler(request) {
                    return Ok(response);
                }
            }
            Err(ForgeError::Transport {
                kind: TransportKind::Other,
                detail: format!("no route for {} {}", request.method.as_str(), request.url),
            })
        }
    }
}
