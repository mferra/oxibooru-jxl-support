use crate::api::error::{ApiError, ApiResult};
use crate::config::Config;
use crate::content::{self, ffmpeg, flash, pdf};
use crate::model::enums::{MimeType, PostType};
use image::codecs::gif::GifDecoder;
use image::{AnimationDecoder, DynamicImage, ImageDecoder, ImageFormat, ImageReader, Limits, RgbImage, RgbaImage};
use std::fs::File;
use std::io::BufReader;
use std::path::Path;
use std::str::FromStr;
use std::sync::LazyLock;
use std::time::Duration;
use swf::Tag;
use tracing::{debug, error, warn};

/// Infers a [`MimeType`] from the magic bytes at the start of a file's contents,
/// rather than trusting a client-supplied extension or `Content-Type` header.
pub fn infer_mime_type(prefix: &[u8]) -> ApiResult<MimeType> {
    let kind = infer::get(prefix).ok_or(ApiError::MissingContentType)?;
    MimeType::from_str(kind.mime_type()).map_err(Box::from).map_err(ApiError::from)
}

/// Decodes a JPEG XL file at `file_path` using jxl-oxide.
fn decode_jxl(config: &Config, file_path: &Path) -> ApiResult<DynamicImage> {
    let jxl = jxl_oxide::JxlImage::builder()
        .open(file_path)
        .map_err(|e| ApiError::FfmpegError(e.to_string().into()))?;

    let width = jxl.width();
    let height = jxl.height();

    // Every other format is decoded through `image_reader_limits`, but jxl-oxide enforces
    // nothing of its own, so the same ceilings have to be applied by hand. Without them a
    // single large file can exhaust memory: rendering produces one f32 plane per channel
    // before any of it is narrowed to 8 bits, so the peak is several times the size of the
    // image this function returns.
    let limits = image_reader_limits(config);
    if limits.max_image_width.is_some_and(|max| width > max) || limits.max_image_height.is_some_and(|max| height > max)
    {
        let message = format!("JXL is {width}x{height}, which exceeds the maximum decodable dimensions");
        return Err(ApiError::FfmpegError(message.into()));
    }
    let rgba_bytes = u64::from(width) * u64::from(height) * 4;
    if limits.max_alloc.is_some_and(|max| rgba_bytes > max) {
        let message = format!("JXL is {width}x{height}, which needs {rgba_bytes} bytes to decode");
        return Err(ApiError::FfmpegError(message.into()));
    }

    let frame = jxl
        .render_frame(0)
        .map_err(|e| ApiError::FfmpegError(e.to_string().into()))?;

    // image_planar() → Vec<FrameBuffer>, one element per channel
    let fb = frame.image_planar();
    let num_channels = fb.len();

    let to_u8 = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
    let npixels = (width * height) as usize;

    if num_channels >= 4 {
        let (r, g, b, a) = (fb[0].buf(), fb[1].buf(), fb[2].buf(), fb[3].buf());
        let mut bytes = Vec::with_capacity(npixels * 4);
        for i in 0..npixels {
            bytes.push(to_u8(r[i]));
            bytes.push(to_u8(g[i]));
            bytes.push(to_u8(b[i]));
            bytes.push(to_u8(a[i]));
        }
        RgbaImage::from_raw(width, height, bytes)
            .map(DynamicImage::ImageRgba8)
            .ok_or_else(|| ApiError::FfmpegError("JXL buffer size mismatch".into()))
    } else {
        let r = fb[0].buf();
        let g = if num_channels >= 2 { fb[1].buf() } else { r };
        let b = if num_channels >= 3 { fb[2].buf() } else { r };
        let mut bytes = Vec::with_capacity(npixels * 3);
        for i in 0..npixels {
            bytes.push(to_u8(r[i]));
            bytes.push(to_u8(g[i]));
            bytes.push(to_u8(b[i]));
        }
        RgbImage::from_raw(width, height, bytes)
            .map(DynamicImage::ImageRgb8)
            .ok_or_else(|| ApiError::FfmpegError("JXL buffer size mismatch".into()))
    }
}

/// Returns a representative image for the given content.
/// For images, this is simply the decoded image.
/// For videos, it is the first frame of the video.
/// For Flash media, it is the largest image that can be decoded from the Flash tags.
pub fn representative_image(config: &Config, file_path: &Path, mime_type: MimeType) -> ApiResult<DynamicImage> {
    match PostType::from(mime_type) {
        PostType::Image | PostType::Animation => image(config, file_path, mime_type),
        PostType::Video => ffmpeg_frame(file_path, PostType::Video).and_then(|frame| frame.ok_or(ApiError::EmptyVideo)),
        PostType::Flash => flash_image(config, file_path).and_then(|frame| frame.ok_or(ApiError::EmptySwf)),
        PostType::Document => pdf::preview_image(file_path),
    }
}

/// Returns if the video at `path` has an audio channel.
///
/// The answer is `FFmpeg`'s exit status rather than anything scraped from its log: mapping
/// `0:a:0` succeeds only if the file has an audio stream. `-c copy` means no audio decoder is
/// needed, so this works even for codecs the bundled `FFmpeg` cannot decode.
pub fn video_has_audio(path: &Path) -> bool {
    let description = format!("probing {} for audio", path.display());
    let output = ffmpeg::run(
        &description,
        &[
            "-i",
            &path.to_string_lossy(),
            "-map",
            "0:a:0",
            "-c",
            "copy",
            "-t",
            "0",
            "-f",
            "null",
            "-",
        ],
        *FFMPEG_TIMEOUT,
    );

    match output {
        Ok(_) => true,
        // A file with no audio stream fails here, which is the common case and not worth a
        // log line. A genuinely broken file fails too, but it is about to be decoded for a
        // thumbnail, and that is where the real error belongs.
        Err(err) => {
            debug!("No audio stream in {}: {err}", path.display());
            false
        }
    }
}

/// Returns if the swf at `path` has audio.
pub fn swf_has_audio(path: &Path) -> ApiResult<bool> {
    let file = File::open(path)?;
    let reader = BufReader::new(file);
    let swf_buf = swf::decompress_swf(reader)?;
    let swf = swf::parse_swf(&swf_buf)?;

    Ok(swf.tags.iter().any(|tag| {
        matches!(
            tag,
            Tag::DefineButtonSound(_)
                | Tag::DefineSound(_)
                | Tag::SoundStreamBlock(_)
                | Tag::SoundStreamHead(_)
                | Tag::SoundStreamHead2(_)
                | Tag::StartSound(_)
                | Tag::StartSound2 { .. }
        )
    }))
}

/// Decodes a raw array of bytes into pixel data.
pub fn image(config: &Config, file_path: &Path, mime_type: MimeType) -> ApiResult<DynamicImage> {
    if mime_type == MimeType::Jxl {
        return decode_jxl(config, file_path);
    }
    if let Some(format) = mime_type.to_image_format() {
        let mut reader = content::map_read_result(File::open(file_path))
            .map(BufReader::new)
            .map(ImageReader::new)?;
        reader.set_format(format);
        reader.limits(image_reader_limits(config));

        // Browsers honour EXIF orientation when displaying the original file, so the decoded
        // pixels have to be rotated to match. Otherwise thumbnails come out sideways, and
        // anything re-encoded from them (JXL conversion, transcoding) loses the orientation
        // for good, since the EXIF block is not carried over.
        let mut decoder = reader.into_decoder()?;
        let orientation = decoder.orientation()?;

        let mut image = DynamicImage::from_decoder(decoder)?;
        image.apply_orientation(orientation);
        Ok(image)
    } else {
        ffmpeg_frame(file_path, PostType::Image)?
            .ok_or(ApiError::FfmpegError(format!("Unable to decode {mime_type} image with FFmpeg").into()))
    }
}

/// Wall-clock limit for a single `FFmpeg` invocation: `limits.ffmpeg_timeout_seconds` from the
/// config, overridable with the `FFMPEG_TIMEOUT` environment variable (in seconds).
///
/// `FFmpeg` has no timeout of its own, and a truncated or malformed file can leave it spinning
/// or blocked forever. Without a limit, one bad post wedges whichever worker thread picked it
/// up for the rest of an admin task, and enough of them stall the task completely.
static FFMPEG_TIMEOUT: LazyLock<Duration> =
    LazyLock::new(|| ffmpeg::env_timeout("FFMPEG_TIMEOUT", ffmpeg::default_timeout_seconds(120)));

/// Decodes a representative frame of the image or video at the given `path`.
///
/// This reads the raw frame off `FFmpeg`'s stdout directly rather than through
/// `ffmpeg-sidecar`'s event stream. The sidecar only starts draining stdout once it has
/// parsed the output stream description, and it gives up on that description when the frame
/// rate is printed in `FFmpeg`'s abbreviated form ("1k fps"), which is common for variable
/// frame rate recordings. `FFmpeg` then blocks forever writing a frame far larger than the
/// pipe buffer into a pipe nobody is reading.
fn ffmpeg_frame(path: &Path, post_type: PostType) -> ApiResult<Option<DynamicImage>> {
    let (filter, channels) = match post_type {
        PostType::Image | PostType::Animation => ("format=rgba", 4),
        PostType::Video | PostType::Flash | PostType::Document => ("thumbnail,format=rgb24", 3),
    };

    let description = format!("extracting a frame from {}", path.display());
    let output = ffmpeg::run(
        &description,
        &[
            "-i",
            &path.to_string_lossy(),
            "-vf",
            filter,
            "-frames:v",
            "1",
            "-f",
            "rawvideo",
            "-",
        ],
        *FFMPEG_TIMEOUT,
    )?;

    if output.stdout.is_empty() {
        return Ok(None);
    }

    let byte_count = output.stdout.len();
    let (width, height) = frame_dimensions(&output.log_tail, byte_count, channels).ok_or_else(|| {
        let message = format!(
            "Cannot determine the dimensions of the {byte_count} byte frame produced while \
             {description}. {}",
            ffmpeg::summarize(&output.log_tail)
        );
        ApiError::FfmpegError(message.into())
    })?;

    let mut data = output.stdout;
    data.truncate(width as usize * height as usize * channels);

    let frame = if channels == 4 {
        RgbaImage::from_raw(width, height, data).map(DynamicImage::ImageRgba8)
    } else {
        RgbImage::from_raw(width, height, data).map(DynamicImage::ImageRgb8)
    };
    frame
        .map(Some)
        .ok_or(ApiError::FrameBufferMismatch(width, height, byte_count))
}

/// Recovers the geometry of a raw frame from `FFmpeg`'s log.
///
/// `FFmpeg` reports this nowhere except its human-readable stream lines, so it is scraped out
/// of the `648x384` in those. Every candidate is checked against the number of bytes actually
/// received, so a wrong match would have to divide the frame exactly; that check, rather than
/// the shape of the log line, is what makes this reliable.
fn frame_dimensions(log_tail: &[String], byte_count: usize, channels: usize) -> Option<(u32, u32)> {
    // Later lines describe the output, which is what was written to stdout.
    log_tail
        .iter()
        .rev()
        .flat_map(|line| dimension_candidates(line))
        .find(|&(width, height)| {
            let frame_size = width as usize * height as usize * channels;
            frame_size > 0 && byte_count >= frame_size && byte_count.is_multiple_of(frame_size)
        })
}

/// Yields every `WIDTHxHEIGHT` token in `line`, along with false positives such as the `0x...`
/// of a codec tag, which the caller is expected to reject.
fn dimension_candidates(line: &str) -> impl Iterator<Item = (u32, u32)> + '_ {
    line.split(|character: char| !character.is_ascii_digit() && character != 'x')
        .filter_map(|token| {
            let (width, height) = token.split_once('x')?;
            Some((width.parse().ok()?, height.parse().ok()?))
        })
}

/// Decodes a representative frame of the flash file at the given `path`.
fn flash_image(config: &Config, path: &Path) -> ApiResult<Option<DynamicImage>> {
    // First try feeding to FFmpeg for a representative frame
    match ffmpeg_frame(path, PostType::Flash) {
        Ok(Some(frame)) => return Ok(Some(frame)),
        Ok(None) => warn!("FFmpeg gave no image output for flash file, falling back to parsing flash tags..."),
        Err(err) => error!("Failed to extract thumbnail with FFmpeg: {err}"),
    }

    let file = File::open(path)?;
    let reader = BufReader::new(file);
    let swf_buf = swf::decompress_swf(reader)?;
    let swf = swf::parse_swf(&swf_buf)?;

    // If FFmpeg fails to output an image, manually search flash tags for a decodable image
    let encoding_table = swf
        .tags
        .iter()
        .find_map(|tag| {
            if let Tag::JpegTables(table) = tag {
                Some(table)
            } else {
                None
            }
        })
        .copied();
    let image_iter = swf
        .tags
        .iter()
        .filter_map(|tag| match tag {
            Tag::DefineBits { id: _, jpeg_data } => {
                let jpeg_data = flash::glue_tables_to_jpeg(jpeg_data, encoding_table);
                Some(image::load_from_memory_with_format(&jpeg_data, ImageFormat::Jpeg).map_err(flash::Error::from))
            }
            Tag::DefineBitsLossless(bits) => flash::decode_define_bits_lossless(bits).transpose(),
            Tag::DefineBitsJpeg2 { id: _, jpeg_data } => Some(flash::decode_define_bits_jpeg(jpeg_data, None)),
            Tag::DefineBitsJpeg3(bits) => Some(flash::decode_define_bits_jpeg(bits.data, Some(bits.alpha_data))),
            _ => None,
        })
        .filter_map(|image_result| match image_result {
            Ok(image) => Some(image),
            Err(err) => {
                error!("Failure to decode flash image: {err}");
                None
            }
        });

    // Find image with largest effective width after cropping for thumbnails
    Ok(image_iter.max_by_key(|image| {
        // Convert values to `u64` to avoid overflow.
        let thumbnail_width = u64::from(config.thumbnails.post_width);
        let thumbnail_height = u64::from(config.thumbnails.post_height);
        let image_width = u64::from(image.width());
        let image_height = u64::from(image.height());

        // Condition is equivalent to image_aspect_ratio > config_thumbnail_aspect_ratio
        if image_width * thumbnail_height > thumbnail_width * image_height {
            image_height * thumbnail_width / thumbnail_height
        } else {
            image_width
        }
    }))
}

/// Returns the post type based on file content for formats where [`PostType::from`] can be
/// wrong: not every GIF is animated, and some AVIF are. For everything else, this just
/// defers to the mime type.
pub fn detect_post_type(config: &Config, file_path: &Path, mime_type: MimeType) -> ApiResult<PostType> {
    let is_animated = match mime_type {
        MimeType::Avif => Some(avif_is_animated(file_path)),
        MimeType::Gif => Some(gif_is_animated(config, file_path)?),
        _ => None,
    };
    Ok(match is_animated {
        Some(true) => PostType::Animation,
        Some(false) => PostType::Image,
        None => PostType::from(mime_type),
    })
}

/// Returns `true` if the GIF at `path` has more than one frame.
fn gif_is_animated(config: &Config, path: &Path) -> ApiResult<bool> {
    let file = content::map_read_result(File::open(path))?;
    let mut decoder = GifDecoder::new(BufReader::new(file))?;
    decoder.set_limits(image_reader_limits(config))?;

    // GIF doesn't store a frame count, so just check for a second frame.
    let mut frames = decoder.into_frames();
    Ok(frames.nth(1).is_some())
}

/// Uses `FFmpeg` to determine if the AVIF at `path` contains more than one frame.
///
/// Each video stream is decoded to 1x1 RGB frames, so the frame count is simply the number of
/// bytes `FFmpeg` writes divided by three. Counting bytes instead of parsed events keeps this
/// honest on files whose stream description `ffmpeg-sidecar` cannot parse, where it would
/// otherwise see no frames at all and call an animation still.
///
/// Every stream has to be checked, not just the first: an animated AVIF typically carries its
/// still preview as stream 0 and the animation as stream 1.
fn avif_is_animated(path: &Path) -> bool {
    /// A 1x1 RGB frame.
    const BYTES_PER_FRAME: usize = 3;
    /// The loop stops at the first stream index that doesn't exist; this only bounds a
    /// pathological file that reports arbitrarily many.
    const MAX_VIDEO_STREAMS: u32 = 16;

    let path_str = path.to_string_lossy();
    for stream_index in 0..MAX_VIDEO_STREAMS {
        let map = format!("0:v:{stream_index}");
        let description = format!("checking stream {stream_index} of {} for animation", path.display());
        let output = ffmpeg::run(
            &description,
            &[
                "-i",
                &path_str,
                "-map",
                &map,
                "-frames:v",
                "2",
                "-vf",
                "scale=1:1:flags=neighbor",
                "-f",
                "rawvideo",
                "-pix_fmt",
                "rgb24",
                "-",
            ],
            *FFMPEG_TIMEOUT,
        );

        match output {
            Ok(output) if output.stdout.len() > BYTES_PER_FRAME => return true,
            Ok(_) => {}
            // Asking for a stream past the last one is how this loop ends, so a failure is
            // only worth mentioning for the first stream. Even then it isn't fatal: the image
            // crate may still decode the file, so fall back to treating it as a still.
            Err(err) => {
                if stream_index == 0 {
                    warn!("Cannot check {} for animation, assuming it is still: {err}", path.display());
                }
                break;
            }
        }
    }
    false
}

/// Returns maximum decoded image size.
fn image_reader_limits(config: &Config) -> Limits {
    let max_allocation = u64::try_from(config.limits.max_image_allocation).unwrap_or(u64::MAX);

    let mut limits = Limits::no_limits();
    limits.max_alloc = Some(max_allocation);
    limits.max_image_width = Some(config.limits.max_image_width);
    limits.max_image_height = Some(config.limits.max_image_height);
    limits
}

#[cfg(test)]
mod test {
    use super::*;

    /// FFmpeg's real output for a 640x480 VP8 file whose frame rate prints as "1k fps",
    /// which is what `ffmpeg-sidecar` failed to parse.
    const RAW_VIDEO_LOG: &[&str] = &[
        "Input #0, matroska,webm, from 'hang.webm':",
        "  Duration: 00:00:00.15, start: 0.000000, bitrate: 1711 kb/s",
        "  Stream #0:0: Video: vp8, yuv420p(tv, progressive), 640x480, SAR 1:1 DAR 4:3, 1k fps, 1k tbr, 1k tbn",
        "Stream mapping:",
        "  Stream #0:0 -> #0:0 (vp8 (native) -> rawvideo (native))",
        "Output #0, rawvideo, to 'pipe:':",
        "  Stream #0:0: Video: rawvideo (RGB[24] / 0x18424752), rgb24(pc, gbr/unknown/unknown, \
         progressive), 640x480 [SAR 1:1 DAR 4:3], q=2-31, 7372800 kb/s, 1k fps, 1k tbn",
        "[out#0/rawvideo @ 0x59561a36b880] video:900KiB audio:0KiB muxing overhead: 0.000000%",
        "frame=    1 fps=0.0 q=-0.0 Lsize=     900KiB time=00:00:00.05 speed=0.982x",
    ];

    #[test]
    fn frame_dimensions_from_ffmpeg_log() {
        let log: Vec<String> = RAW_VIDEO_LOG.iter().map(|line| (*line).to_owned()).collect();
        assert_eq!(frame_dimensions(&log, 640 * 480 * 3, 3), Some((640, 480)));
    }

    #[test]
    fn frame_dimensions_rejects_codec_tags() {
        // `0x18424752` and `0x59561a36b880` look like dimensions but can't divide the frame.
        let candidates: Vec<_> = RAW_VIDEO_LOG
            .iter()
            .flat_map(|line| dimension_candidates(line))
            .collect();
        assert!(candidates.contains(&(0, 18424752)), "the codec tag is a candidate");
        assert_eq!(frame_dimensions(&["  0x18424752".to_owned()], 640 * 480 * 3, 3), None);
    }

    #[test]
    fn frame_dimensions_requires_a_whole_number_of_frames() {
        let log = ["  Stream #0:0: Video: rawvideo, rgb24, 640x480".to_owned()];
        assert_eq!(frame_dimensions(&log, 640 * 480 * 3, 3), Some((640, 480)));
        assert_eq!(frame_dimensions(&log, 640 * 480 * 3 - 1, 3), None, "truncated frame");
        assert_eq!(frame_dimensions(&log, 640 * 480 * 4, 4), Some((640, 480)), "rgba");
        assert_eq!(frame_dimensions(&log, 0, 3), None, "no output at all");
    }
}
