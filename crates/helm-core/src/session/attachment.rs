//! Images sent with messages: checked where they enter the core and kept
//! under `~/.helm/attachments` (`docs/specs/M2-session.md` §2.9, 2.4d).

use std::path::{Path, PathBuf};

use base64::Engine;
use helm_protocol::core::{ImageInput, RpcError};

/// A checked, decoded image.
#[derive(Debug)]
pub(super) struct Attachment {
    extension: &'static str,
    bytes: Vec<u8>,
}

impl TryFrom<&ImageInput> for Attachment {
    type Error = RpcError;

    /// Accepts the image types and sizes messages may carry.
    fn try_from(image: &ImageInput) -> Result<Self, RpcError> {
        let extension = match image.mime_type.as_str() {
            "image/png" => "png",
            "image/jpeg" => "jpg",
            "image/gif" => "gif",
            "image/webp" => "webp",
            other => {
                tracing::warn!("refused an image of type {}", other);
                return Err(RpcError::new(
                    RpcError::INVALID_PARAMS,
                    format!("unsupported image type {other}"),
                ));
            }
        };
        // Base64 holds 3 bytes in 4 characters: refuse before decoding.
        if image.data.len() / 4 * 3 > ImageInput::MAX_BYTES + 3 {
            return Err(Self::too_large());
        }
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(&image.data)
            .map_err(|error| {
                tracing::warn!(
                    "refused an image that is not base64: {}",
                    error
                );
                RpcError::new(
                    RpcError::INVALID_PARAMS,
                    format!("image data is not base64: {error}"),
                )
            })?;
        if bytes.len() > ImageInput::MAX_BYTES {
            return Err(Self::too_large());
        }
        Ok(Self { extension, bytes })
    }
}

impl Attachment {
    /// Checks every image of a message.
    pub(super) fn check_all(
        images: &[ImageInput],
    ) -> Result<Vec<Self>, RpcError> {
        if images.len() > ImageInput::MAX_COUNT {
            return Err(RpcError::new(
                RpcError::INVALID_PARAMS,
                format!("at most {} images per message", ImageInput::MAX_COUNT),
            ));
        }
        images.iter().map(Self::try_from).collect()
    }

    /// Writes it into `folder` under a fresh name; the file's path.
    pub(super) fn save(&self, folder: &Path) -> Result<PathBuf, String> {
        std::fs::create_dir_all(folder).map_err(|error| {
            format!("cannot create {}: {error}", folder.display())
        })?;
        let path =
            folder.join(format!("{}.{}", uuid::Uuid::new_v4(), self.extension));
        std::fs::write(&path, &self.bytes).map_err(|error| {
            format!("cannot write {}: {error}", path.display())
        })?;
        Ok(path)
    }

    /// The error for an image over the size limit.
    fn too_large() -> RpcError {
        RpcError::new(
            RpcError::INVALID_PARAMS,
            format!(
                "images are at most {} MB",
                ImageInput::MAX_BYTES / 1024 / 1024
            ),
        )
    }
}

#[cfg(test)]
mod tests {
    use base64::Engine;
    use helm_protocol::core::ImageInput;

    use super::Attachment;

    /// An image of `mime_type` holding `bytes`.
    fn image(mime_type: &str, bytes: &[u8]) -> ImageInput {
        ImageInput {
            mime_type: mime_type.to_owned(),
            data: base64::engine::general_purpose::STANDARD.encode(bytes),
        }
    }

    #[test]
    fn only_known_types_sizes_and_counts_pass() {
        Attachment::try_from(&image("image/png", b"png")).expect("png passes");
        Attachment::try_from(&image("image/svg+xml", b"<svg/>"))
            .expect_err("refused");
        let huge = vec![0; ImageInput::MAX_BYTES + 1];
        Attachment::try_from(&image("image/png", &huge)).expect_err("refused");
        let not_base64 = ImageInput {
            mime_type: "image/png".to_owned(),
            data: "%%%".to_owned(),
        };
        Attachment::try_from(&not_base64).expect_err("refused");
        let many = vec![image("image/gif", b"gif"); ImageInput::MAX_COUNT + 1];
        Attachment::check_all(&many).expect_err("refused");
    }
}
