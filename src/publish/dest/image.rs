//! The `image` channel: the released image in the forge's container registry, tagged with the version.
//!
//! The configuration, the layer and the manifest are the release's own files, byte for byte; the base's layers are copied
//! from the base's registry by their digests. A tag is never moved: the same digest under it is done, another one stops.
//! A blob the registry holds is not sent again, so a push that stopped half way is completed by the next start.

use super::{rejection, upload_error, Arc};
use crate::image::registry::Registry;
use crate::image::{assemble, digest_of, Base};
use crate::publish::engine::{Destination, Observed, UploadError};
use crate::publish::secret::{Secret, FORGE_WRITE};
use crate::{Error, Result};
use cidf::http::Http;

/// What one image release pushes.
pub struct Image {
    pub target: Registry,
    pub base: Registry,
    pub name: String,
    pub version: String,
    pub manifest: Vec<u8>,
    pub config: Vec<u8>,
    pub layer: Vec<u8>,
}

impl Image {
    /// The destination of a release's image. The three files must belong together (the manifest names the other two),
    /// else the release is refused.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        http: Arc<dyn Http>,
        forge: &str,
        owner: &str,
        token: &str,
        base: &Base,
        name: &str,
        version: &str,
        files: [Vec<u8>; 3],
    ) -> Result<Image> {
        let [config, layer, manifest] = files;
        let document: serde_json::Value = serde_json::from_slice(&manifest)?;
        let top = assemble::layers(&document)?.pop();
        if document["config"]["digest"] != digest_of(&config).as_str()
            || top.map(|(_, digest, _)| digest) != Some(digest_of(&layer))
        {
            return Err(Error::Refused(
                "the release's image manifest does not name the release's configuration and layer"
                    .into(),
            ));
        }
        // A registry's names are lower case; the forge takes its owners in either.
        let repository = format!("{}/{name}", owner.to_ascii_lowercase());
        Ok(Image {
            target: Registry::push(http.clone(), forge, &repository, owner, token)?,
            base: Registry::pull(http, base),
            name: name.to_owned(),
            version: version.to_owned(),
            manifest,
            config,
            layer,
        })
    }

    /// Send one blob unless the registry holds it. `bytes` is read only then.
    fn send_blob(
        &self,
        digest: &str,
        bytes: impl FnOnce() -> std::result::Result<Vec<u8>, UploadError>,
    ) -> std::result::Result<(), UploadError> {
        let held = self
            .target
            .holds_blob(digest)
            .map_err(|e| UploadError::Refused(format!("cannot look for {digest}: {e}")))?;
        if held {
            return Ok(());
        }
        let bytes = bytes()?;
        let opened = self.target.open_upload().map_err(upload_error)?;
        if opened.status != 202 {
            return Err(rejection(&opened));
        }
        let location = opened
            .header("location")
            .ok_or_else(|| UploadError::Refused("an upload was opened without an address".into()))?
            .to_owned();
        let done = self
            .target
            .finish_upload(&location, digest, bytes)
            .map_err(upload_error)?;
        if done.status == 201 {
            Ok(())
        } else {
            Err(rejection(&done))
        }
    }
}

impl Destination for Image {
    fn id(&self) -> String {
        format!("image:{}", self.name)
    }
    fn registry(&self) -> &str {
        "image"
    }
    fn credential(&self) -> Option<&'static str> {
        Some(FORGE_WRITE)
    }
    fn name(&self) -> String {
        self.name.clone()
    }
    fn version(&self) -> String {
        self.version.clone()
    }
    fn expected(&self) -> String {
        digest_of(&self.manifest)
    }

    fn observe(&self) -> Result<Observed> {
        let answer = self.target.manifest(&self.version)?;
        Ok(match answer.status {
            200 if answer.body == self.manifest => Observed::Same,
            200 => Observed::Different(digest_of(&answer.body)),
            404 => Observed::VersionAbsent,
            other => super::unverifiable(format!("the registry answered {other}")),
        })
    }

    // The registry was built with the forge's token, which the unit reads anyway for its gates.
    fn upload(&self, _: Option<&Secret>) -> std::result::Result<(), UploadError> {
        let document: serde_json::Value = serde_json::from_slice(&self.manifest)
            .map_err(|e| UploadError::Refused(e.to_string()))?;
        let mut layers =
            assemble::layers(&document).map_err(|e| UploadError::Refused(e.to_string()))?;
        let top = layers.pop();
        for (_, digest, size) in layers {
            self.send_blob(&digest, || {
                let bytes = self
                    .base
                    .blob(&digest)
                    .map_err(|e| UploadError::Refused(format!("the base's layer: {e}")))?;
                if bytes.len() as u64 == size {
                    Ok(bytes)
                } else {
                    Err(UploadError::Refused(format!(
                        "the base's layer {digest} has {} bytes, its manifest names {size}",
                        bytes.len()
                    )))
                }
            })?;
        }
        if let Some((_, digest, _)) = top {
            self.send_blob(&digest, || Ok(self.layer.clone()))?;
        }
        self.send_blob(&digest_of(&self.config), || Ok(self.config.clone()))?;
        // The registry would move a tag that appeared meanwhile: look once more right before it is written.
        match self.observe() {
            Ok(Observed::VersionAbsent) => {}
            Ok(Observed::Same) => return Ok(()),
            Ok(other) => {
                return Err(UploadError::Refused(format!(
                    "the tag {} is not free: {other:?}",
                    self.version
                )))
            }
            Err(error) => return Err(UploadError::Refused(error.to_string())),
        }
        let media_type = document["mediaType"].as_str().unwrap_or_default();
        let done = self
            .target
            .put_manifest(&self.version, media_type, self.manifest.clone())
            .map_err(upload_error)?;
        if done.status == 201 {
            Ok(())
        } else {
            Err(rejection(&done))
        }
    }
}
