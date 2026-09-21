use crate::api::error::ApiResult;
use crate::content::hash::{Checksum, Md5Checksum};
use crate::content::signature::COMPRESSED_SIGNATURE_LEN;
use crate::content::thumbnail::ThumbnailType;
use crate::content::upload::UploadToken;
use crate::app::Context;
use crate::content::{decode, encode, hash, signature, thumbnail, transcode};
use crate::extract::Ctx;
use crate::model::enums::{MimeType, PostFlag, PostFlags, PostType};
use crate::{content, filesystem};
use image::DynamicImage;
use image::error::LimitErrorKind;
use std::collections::VecDeque;
use tracing::warn;

/// Stores properties of content that are costly to compute (usually require reading/decoding entire file).
#[derive(Clone)]
pub struct CachedProperties {
    pub token: UploadToken,
    pub checksum: Checksum,
    pub md5_checksum: Md5Checksum,
    pub signature: [i64; COMPRESSED_SIGNATURE_LEN],
    pub thumbnail: DynamicImage,
    pub width: i32,
    pub height: i32,
    pub mime_type: MimeType,
    pub file_size: i64,
    pub flags: PostFlags,
    /// The semantic post type, which may differ from PostType::from(mime_type) for animated WebP
    /// and for GIF transcoded to MP4 AV1 (which becomes Video).
    pub post_type: PostType,
    /// DCT-based perceptual hash computed from the representative image before transcoding.
    pub phash: i64,
}

/// A simple ring buffer that stores [`CachedProperties`].
pub struct RingCache {
    data: VecDeque<CachedProperties>,
    max_size: usize,
}

impl RingCache {
    pub fn new(max_size: usize) -> Self {
        Self {
            data: VecDeque::new(),
            max_size,
        }
    }

    fn insert(&mut self, value: CachedProperties) {
        self.data.push_back(value);
        if self.data.len() > self.max_size {
            self.data.pop_front();
        }
    }

    fn remove(&mut self, key: &UploadToken) -> Option<CachedProperties> {
        self.data
            .iter()
            .position(|value| &value.token == key)
            .and_then(|pos| self.data.remove(pos))
    }
}

/// Computes content properties and caches them in memory.
pub fn compute_properties(ctx: &Ctx, content_token: UploadToken) -> ApiResult<CachedProperties> {
    let properties = compute_properties_no_cache(ctx, content_token)?;

    let properties_copy = properties.clone();
    ctx.get_content_cache().insert(properties);

    Ok(properties_copy)
}

/// Returns cached properties of content or computes them if not in cache.
pub fn remove_or_compute_properties(ctx: &Ctx, content_token: UploadToken) -> ApiResult<CachedProperties> {
    let maybe_properties = ctx.get_content_cache().remove(&content_token);
    match maybe_properties {
        Some(properties) => Ok(properties),
        None => compute_properties_no_cache(ctx, content_token),
    }
}

/// Computes content properties without storing them in cache.
///
/// Takes a [`Context`] rather than a [`Ctx`] so that it can also be called
/// from admin tasks, which have no request-scoped connection pool.
pub fn compute_properties_no_cache(ctx: &Context, token: UploadToken) -> ApiResult<CachedProperties> {
    let temp_path = token.path(&ctx.config);
    let mime_type = token.mime_type();

    // Detect animated WebP/GIF/AVIF before classifying post type — always active regardless
    // of the transcoding flag so the stored type is always correct.
    let is_animated_webp = mime_type == MimeType::Webp && transcode::webp_is_animated(&temp_path);
    let post_type = if is_animated_webp {
        PostType::Animation
    } else {
        decode::detect_post_type(&ctx.config, &temp_path, mime_type)?
    };

    let has_sound = match post_type {
        PostType::Image | PostType::Animation | PostType::Document => false,
        PostType::Video => decode::video_has_audio(&temp_path),
        PostType::Flash => decode::swf_has_audio(&temp_path)?,
    };
    let flags = if has_sound {
        PostFlags::one(PostFlag::Sound)
    } else {
        PostFlags::none()
    };

    // Decode representative image for signature, thumbnail, and pHash computation (from original file).
    let image = decode::representative_image(&ctx.config, &temp_path, mime_type)?;
    let computed_signature = signature::compute(&image);
    let computed_phash = hash::compute_phash(&image);
    let width = i32::try_from(image.width()).map_err(|_| LimitErrorKind::DimensionError)?;
    let height = i32::try_from(image.height()).map_err(|_| LimitErrorKind::DimensionError)?;

    // Optionally transcode; this replaces the temp file and recomputes token/mime/checksums.
    let (final_token, final_mime, final_post_type, file_size, checksum, md5_checksum) =
        if ctx.config.transcoding.enabled {
            maybe_transcode(ctx, token, mime_type, post_type, is_animated_webp, &image)?
        } else {
            let file_size = content::map_read_result(filesystem::file_size(&temp_path))?;
            let (checksum, md5_checksum) = content::map_read_result(hash::compute_checksums(&temp_path))?;
            (token, mime_type, post_type, file_size, checksum, md5_checksum)
        };

    Ok(CachedProperties {
        token: final_token,
        checksum,
        md5_checksum,
        signature: computed_signature,
        // Created last, since it consumes the image the transcoder above still needed.
        thumbnail: thumbnail::create(&ctx.config, image, ThumbnailType::Post),
        width,
        height,
        mime_type: final_mime,
        file_size,
        flags,
        post_type: final_post_type,
        phash: computed_phash,
    })
}

/// Transcodes the uploaded content when applicable and writes it to a new temp file.
///
/// Returns `(token, mime_type, post_type, file_size, checksum, md5_checksum)`.
/// Checksums always correspond to the stored (possibly transcoded) file so that the
/// integrity check and duplicate detection work correctly.
fn maybe_transcode(
    ctx: &Context,
    token: UploadToken,
    mime_type: MimeType,
    post_type: PostType,
    is_animated_webp: bool,
    image: &DynamicImage,
) -> ApiResult<(UploadToken, MimeType, PostType, i64, Checksum, Md5Checksum)> {
    let temp_path = token.path(&ctx.config);
    let tc = &ctx.config.transcoding;

    let transcoded: Option<(Vec<u8>, MimeType)> = match (post_type, mime_type) {
        // Already JXL — nothing to do.
        (PostType::Image, MimeType::Jxl) => None,
        // Animated WebP — already the best animation format, leave it.
        (PostType::Animation, MimeType::Webp) if is_animated_webp => None,
        // GIF animation → animated WebP or AV1 MP4 (pick smaller when configured).
        (PostType::Animation, MimeType::Gif) => Some(transcode::transcode_gif(
            &temp_path,
            tc.animation_format,
            ctx.av1_supported,
        )?),
        // Static images in configured formats → JXL at configured quality.
        (PostType::Image, _) if tc.converts_to_jxl(mime_type) => {
            Some((encode::to_jxl(image, tc.image_quality)?, MimeType::Jxl))
        }
        // Video, Flash, excluded image formats, and anything else: leave untouched.
        _ => None,
    };

    // Keep the original when transcoding wouldn't actually save space.
    let original_size = content::map_read_result(filesystem::file_size(&temp_path))?;
    let transcoded = transcoded.filter(|(bytes, _)| (bytes.len() as i64) < original_size);

    if let Some((bytes, new_mime)) = transcoded {
        // Write transcoded bytes to a new temp token so the file extension is correct.
        let new_token = UploadToken::new(new_mime);
        let new_path = new_token.path(&ctx.config);
        content::map_read_result(filesystem::create_parent_directories(&new_path))?;
        content::map_read_result(std::fs::write(&new_path, &bytes))?;

        // Remove the original temp file; non-fatal — the cleanup task handles leftovers.
        if let Err(err) = std::fs::remove_file(&temp_path) {
            warn!("Could not remove original temp file after transcoding: {err}");
        }

        let file_size = bytes.len() as i64;
        let (checksum, md5_checksum) = content::map_read_result(hash::compute_checksums(&new_path))?;

        // PostType::from(Webp) == Image, but a GIF transcoded to WebP is still an Animation.
        let new_post_type = if new_mime == MimeType::Webp && post_type == PostType::Animation {
            PostType::Animation
        } else {
            PostType::from(new_mime)
        };

        Ok((new_token, new_mime, new_post_type, file_size, checksum, md5_checksum))
    } else {
        // No transcoding: compute checksums of the original file.
        let (checksum, md5_checksum) = content::map_read_result(hash::compute_checksums(&temp_path))?;
        Ok((token, mime_type, post_type, original_size, checksum, md5_checksum))
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::auth::Client;
    use crate::config;
    use crate::model::enums::UserRank;
    use crate::test::{get_state, media_path};
    use serial_test::parallel;
    use std::sync::Arc;

    #[test]
    #[parallel]
    fn documents_are_stored_untouched() -> ApiResult<()> {
        let mut state = get_state();
        let mut config = config::test_config(None);
        config.data_dir = state.config.data_dir.clone();
        config.transcoding.enabled = true;
        state.config = Arc::new(config);
        let Ctx(ctx, _) = state.make_context(Client::new(None, UserRank::Administrator));

        let contents = std::fs::read(media_path("document.pdf"))?;
        assert_eq!(decode::infer_mime_type(&contents)?, MimeType::Pdf);

        let token = UploadToken::new(MimeType::Pdf);
        let temp_path = token.path(&ctx.config);
        filesystem::create_parent_directories(&temp_path)?;
        std::fs::write(&temp_path, &contents)?;

        let properties = compute_properties_no_cache(&ctx, token)?;
        assert_eq!(properties.post_type, PostType::Document);
        assert_eq!(properties.mime_type, MimeType::Pdf);
        assert_eq!((properties.width, properties.height), (600, 800));
        assert_eq!(properties.file_size, contents.len() as i64);
        assert!(properties.thumbnail.width() > 0);
        assert_eq!(std::fs::read(&temp_path)?, contents, "PDFs are never converted");

        std::fs::remove_file(&temp_path)?;
        Ok(())
    }
}
