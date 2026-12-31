//! The `image` channel: the released image in the forge's container registry, tagged with the version.
//!
//! The configuration and the manifest are the release's own files, byte for byte. The manifest names every layer by its
//! digest: the base's are copied from the base's registry, those of the table are made again from the released files.
//! A tag is never moved: the same digest under it is done, another one stops. A blob the registry holds is neither
//! fetched nor sent, so an image in which one program changed costs that program, and a push that stopped half way is
//! completed by the next start.

use super::{rejection, upload_error, Arc};
use crate::decl::{ImageDecl, ImageFile};
use crate::image::registry::Registry;
use crate::image::{assemble, digest_of, in_layer_order, layer_of, Base, Login};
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
    /// The entries of the table, in the order of their layers: the manifest's last ones.
    pub files: Vec<ImageFile>,
    pub http: Arc<dyn Http>,
    /// What the released files are read with, at the forge's own addresses alone.
    pub login: Login,
}

impl Image {
    /// The destination of a release's image. The two documents must belong together and to the table (the manifest
    /// names the configuration, and has a layer for each entry), else the release is refused.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        http: Arc<dyn Http>,
        forge: &str,
        owner: &str,
        token: &str,
        login: Login,
        declared: &ImageDecl,
        version: &str,
        documents: [Vec<u8>; 2],
    ) -> Result<Image> {
        let [config, manifest] = documents;
        let document: serde_json::Value = serde_json::from_slice(&manifest)?;
        if document["config"]["digest"] != digest_of(&config).as_str()
            || assemble::layers(&document)?.len() < declared.files.len()
        {
            return Err(Error::Refused(
                "the release's image manifest does not name the release's configuration and a layer for each file \
                 of the table"
                    .into(),
            ));
        }
        let name = &declared.name;
        // A registry's names are lower case; the forge takes its owners in either.
        let repository = format!("{}/{name}", owner.to_ascii_lowercase());
        Ok(Image {
            target: Registry::push(http.clone(), forge, &repository, owner, token)?,
            base: Registry::pull(http.clone(), &Base::parse(&declared.base)?),
            name: name.clone(),
            version: version.to_owned(),
            manifest,
            config,
            files: in_layer_order(declared).into_iter().cloned().collect(),
            http,
            login,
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
        // `new` has checked that the table has no more entries than the manifest has layers.
        let tops = layers.split_off(layers.len().saturating_sub(self.files.len()));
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
        for (file, (_, digest, _)) in self.files.iter().zip(tops) {
            self.send_blob(&digest, || {
                layer_of(file, &*self.http, &self.login, &digest)
                    .map_err(|e| UploadError::Refused(e.to_string()))
            })?;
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
