use crate::config::Config;
use crate::filesystem::Directory;
use crate::model::enums::MimeType;
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use blake3::KEY_LEN;
use image::DynamicImage;
use diesel::deserialize::FromSql;
use diesel::expression::AsExpression;
use diesel::pg::{Pg, PgValue};
use diesel::serialize::{Output, ToSql};
use diesel::sql_types::Bytea;
use diesel::{FromSqlRow, deserialize, serialize};
use hex::{FromHex, FromHexError};
use serde::{Serialize, Serializer};
use std::cell::Cell;
use std::fmt::{Display, Formatter};
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use utoipa::ToSchema;

/// Stores a `post_id` and cached post `hash`.
pub struct PostHash<'a> {
    post_id: i64,
    hash: String,
    config: &'a Config,
    has_custom_thumbnail: Cell<Option<bool>>,
}

impl<'a> PostHash<'a> {
    /// Creates a new [`PostHash`]. A `custom_thumbnail_size` can be optionally given to speed
    /// up the generation of thumbnail URLs, as it allows for quickly determining if the custom
    /// or generated thumbnail should be used. If this value is not known `thumbnail_url` will
    /// fall back to checking the filesystem.
    pub fn new(config: &'a Config, post_id: i64, custom_thumbnail_size: Option<i64>) -> Self {
        // This should probably be changed to `blake3::derive_key("Oxibooru content hash", secret.as_bytes())`,
        // but changing it would be a significant breaking change. Maybe something to change for a 1.0 release. (TODO?)
        let key: [u8; KEY_LEN] = std::array::from_fn(|i| config.content_secret.as_bytes().get(i).copied().unwrap_or(0));
        let hash = blake3::keyed_hash(&key, &post_id.to_le_bytes());
        Self {
            hash: URL_SAFE_NO_PAD.encode(hash.as_bytes()),
            post_id,
            config,
            has_custom_thumbnail: Cell::new(custom_thumbnail_size.map(|size| size > 0)),
        }
    }

    pub fn id(&self) -> i64 {
        self.post_id
    }

    pub fn config(&self) -> &Config {
        self.config
    }

    /// Returns URL to post content.
    pub fn content_url(&self, content_type: MimeType) -> String {
        const POSTS_DIRECTORY: Directory = Directory::Posts;
        format!(
            "{}/{POSTS_DIRECTORY}/{self}.{}",
            self.config.data_url.trim_end_matches('/'),
            content_type.extension()
        )
    }

    /// Returns URL to post thumbnail. Will be a generated thumbnail by default or
    /// a custom thumbnail if it exists.
    pub fn thumbnail_url(&self) -> String {
        let thumbnail_folder = if self.has_custom_thumbnail() {
            Directory::CustomThumbnails
        } else {
            Directory::GeneratedThumbnails
        };
        let ext = self.config.thumbnails.format.extension();
        format!("{}/{thumbnail_folder}/{self}.{ext}", self.config.data_url.trim_end_matches('/'))
    }

    /// Returns path to post content on disk.
    pub fn content_path(&self, content_type: MimeType) -> PathBuf {
        let filename = format!("{self}.{}", content_type.extension());
        self.config.path(Directory::Posts).join(filename)
    }

    /// Returns path to generated post thumbnail on disk.
    pub fn generated_thumbnail_path(&self) -> PathBuf {
        self.generated_thumbnail_path_with_ext(self.config.thumbnails.format.extension())
    }

    /// Returns path to generated post thumbnail with an explicit extension.
    /// Use this to locate thumbnails whose format may differ from the current config.
    pub fn generated_thumbnail_path_with_ext(&self, ext: &str) -> PathBuf {
        let filename = format!("{self}.{ext}");
        self.config.path(Directory::GeneratedThumbnails).join(filename)
    }

    /// Returns path to custom post thumbnail on disk.
    pub fn custom_thumbnail_path(&self) -> PathBuf {
        self.custom_thumbnail_path_with_ext(self.config.thumbnails.format.extension())
    }

    /// Returns path to custom post thumbnail with an explicit extension.
    /// Use this to locate thumbnails whose format may differ from the current config.
    pub fn custom_thumbnail_path_with_ext(&self, ext: &str) -> PathBuf {
        let filename = format!("{self}.{ext}");
        self.config.path(Directory::CustomThumbnails).join(filename)
    }

    fn has_custom_thumbnail(&self) -> bool {
        self.has_custom_thumbnail.get().unwrap_or_else(|| {
            // If it is not known, check filesystem
            let custom_thumbnail_exists = self.custom_thumbnail_path().exists();
            self.has_custom_thumbnail.replace(Some(custom_thumbnail_exists));
            custom_thumbnail_exists
        })
    }
}

impl Display for PostHash<'_> {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        let outer_bucket = self.post_id / 1_000_000;
        let inner_bucket = (self.post_id / 10_000) % 100;
        write!(f, "{outer_bucket:06}/{inner_bucket:02}/{}_{}", self.post_id, self.hash)
    }
}

pub type Checksum = GenericChecksum<32>;
pub type Md5Checksum = GenericChecksum<16>;

/// Represents a fixed-size checksum of length `N`.
/// Can be deserialized from the database without allocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, AsExpression, FromSqlRow, ToSchema)]
#[diesel(sql_type = Bytea)]
#[schema(value_type = String, description = "Hex-encoded checksum", pattern = "^[0-9a-fA-F]+$")]
pub struct GenericChecksum<const N: usize>([u8; N]);

impl<const N: usize> GenericChecksum<N> {
    /// Constructs a [`GenericChecksum`] using the first `N` values in a slice of `bytes`.
    /// If the length of the slice is less than `N`, the remaining checksum bytes will be set to 0.
    const fn from_bytes(bytes: &[u8]) -> Self {
        let mut checksum = [0; N];
        let mut index = 0;
        while index < bytes.len() && index < N {
            checksum[index] = bytes[index];
            index += 1;
        }
        Self(checksum)
    }

    #[cfg(test)]
    pub const fn from_bytes_test(bytes: &[u8]) -> Self {
        Self::from_bytes(bytes)
    }
}

impl<const N: usize> AsRef<[u8]> for GenericChecksum<N> {
    fn as_ref(&self) -> &[u8] {
        self.0.as_slice()
    }
}

impl<const N: usize> From<[u8; N]> for GenericChecksum<N> {
    fn from(value: [u8; N]) -> Self {
        Self(value)
    }
}

impl<const N: usize> FromStr for GenericChecksum<N>
where
    [u8; N]: FromHex<Error = FromHexError>,
{
    type Err = FromHexError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        <[u8; N]>::from_hex(s).map(Self)
    }
}

impl<const N: usize> Display for GenericChecksum<N> {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.write_str(&hex::encode(self.0))
    }
}

impl<const N: usize> Serialize for GenericChecksum<N> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&hex::encode(self.0))
    }
}

impl<const N: usize> ToSql<Bytea, Pg> for GenericChecksum<N> {
    fn to_sql<'a>(&'a self, out: &mut Output<'a, '_, Pg>) -> serialize::Result {
        <[u8] as ToSql<Bytea, Pg>>::to_sql(self.as_ref(), out)
    }
}

impl<const N: usize> FromSql<Bytea, Pg> for GenericChecksum<N> {
    fn from_sql(value: PgValue<'_>) -> deserialize::Result<Self> {
        Ok(Self::from_bytes(value.as_bytes()))
    }
}

pub fn gravatar_url(config: &Config, lowercase_username: &str) -> String {
    let username_hash = blake3::hash(lowercase_username.as_bytes());
    let hex_encoded_hash = hex::encode(username_hash.as_bytes());
    format!("https://gravatar.com/avatar/{hex_encoded_hash}?d=retro&s={}", config.thumbnails.avatar_width)
}

/// Computes the BLAKE3 and MD5 checksums of the file at `path` in a single pass.
///
/// BLAKE3 is strongly preferred for duplicate detection. MD5 is vulnerable to collisions
/// and is only computed for convience for search on other sites.
pub fn compute_checksums(path: &Path) -> std::io::Result<(Checksum, Md5Checksum)> {
    const KB: usize = 1024;
    const MB: usize = 1024 * KB;
    const BUFFER_CAPACITY: usize = 4 * MB;

    let mut file = File::open(path)?;
    let mut md5_ctx = md5::Context::new();
    let mut blake3_hasher = blake3::Hasher::new();

    let mut buffer = vec![0; BUFFER_CAPACITY];
    loop {
        let n = file.read(buffer.as_mut_slice())?;
        if n == 0 {
            break;
        }

        blake3_hasher.update(&buffer[..n]);
        md5_ctx.consume(&buffer[..n]);
    }

    let checksum = GenericChecksum(blake3_hasher.finalize().into());
    let md5_checksum = GenericChecksum(md5_ctx.compute().0);
    Ok((checksum, md5_checksum))
}

/// Computes a DCT-based perceptual hash (pHash) of an image.
///
/// Resizes to 32×32 grayscale, applies a 2-D DCT, and encodes the top-left 8×8
/// coefficients as a 64-bit integer.  Images that look alike will have a low
/// Hamming distance between their pHash values regardless of format or resolution.
///
/// Each bit tells if a coefficient is above the median. The first coefficient is the average
/// brightness of the image, which can be hundreds of times larger than the rest, so it's left
/// out: its bit is always 0. Changing how this is computed makes stored hashes incomparable
/// with new ones until `recalculate_phash_total` is run.
pub fn compute_phash(image: &DynamicImage) -> i64 {
    use std::f64::consts::PI;
    const DCT_SIZE: usize = 32;
    const HASH_SIZE: usize = 8;
    // Coefficients of a flat image should all be 0, but aren't quite. Without this margin they
    // would set random bits.
    const ROUNDING_ERROR: f64 = 1e-6;

    let small = image
        .resize_exact(DCT_SIZE as u32, DCT_SIZE as u32, image::imageops::FilterType::Lanczos3)
        .into_luma8();

    let pixels: Vec<f64> = small.pixels().map(|p| p[0] as f64).collect();

    // DCT applied row-by-row; keep only the first HASH_SIZE horizontal frequencies.
    let mut row_dct = [0f64; DCT_SIZE * HASH_SIZE];
    for r in 0..DCT_SIZE {
        for kx in 0..HASH_SIZE {
            let mut sum = 0.0f64;
            for x in 0..DCT_SIZE {
                sum += pixels[r * DCT_SIZE + x]
                    * (PI * kx as f64 * (2 * x + 1) as f64 / (2 * DCT_SIZE) as f64).cos();
            }
            row_dct[r * HASH_SIZE + kx] = sum;
        }
    }

    // DCT applied column-by-column across rows; keep only the first HASH_SIZE vertical frequencies.
    let mut dct2d = [0f64; HASH_SIZE * HASH_SIZE];
    for ky in 0..HASH_SIZE {
        for kx in 0..HASH_SIZE {
            let mut sum = 0.0f64;
            for r in 0..DCT_SIZE {
                sum += row_dct[r * HASH_SIZE + kx]
                    * (PI * ky as f64 * (2 * r + 1) as f64 / (2 * DCT_SIZE) as f64).cos();
            }
            dct2d[ky * HASH_SIZE + kx] = sum;
        }
    }

    let mut sorted = dct2d;
    let frequencies = &mut sorted[1..];
    frequencies.sort_unstable_by(f64::total_cmp);
    let median = frequencies[frequencies.len() / 2];

    let mut hash = 0i64;
    for (i, &val) in dct2d.iter().enumerate().skip(1) {
        if val - median > ROUNDING_ERROR {
            hash |= 1i64 << i;
        }
    }
    hash
}

/// Similar to [`compute_checksum`], except checksum is base64 encoded.
pub fn compute_url_safe_hash(content: &[u8]) -> String {
    let hash = blake3::hash(content);
    URL_SAFE_NO_PAD.encode(hash.as_bytes())
}

#[cfg(test)]
mod test {
    use super::*;
    use image::{Luma, imageops::FilterType};

    fn distance(left: &DynamicImage, right: &DynamicImage) -> u32 {
        (compute_phash(left) ^ compute_phash(right)).count_ones()
    }

    /// A page of `background` with dark blocks on it, like a screenshot or a scanned document.
    fn page(background: u8, blocks: &[(u32, u32, u32, u32)]) -> DynamicImage {
        DynamicImage::ImageLuma8(image::GrayImage::from_fn(400, 300, |x, y| {
            let inside = |&(left, top, width, height): &(u32, u32, u32, u32)| {
                (left..left + width).contains(&x) && (top..top + height).contains(&y)
            };
            let is_dark = blocks.iter().any(inside);
            Luma([background - 40 * u8::from(is_dark)])
        }))
    }

    /// The average brightness used to drown out everything else, giving all of these the same hash.
    #[test]
    fn phash_distinguishes_bright_images() {
        let pages = [
            page(255, &[(20, 20, 200, 30)]),
            page(255, &[(150, 200, 220, 60)]),
            page(255, &[(20, 20, 60, 260), (300, 40, 80, 80)]),
        ];
        for (i, left) in pages.iter().enumerate() {
            for right in &pages[i + 1..] {
                assert!(distance(left, right) > 12, "distance is only {}", distance(left, right));
            }
        }
    }

    #[test]
    fn phash_ignores_resolution_and_brightness() {
        let blocks = [(20, 20, 60, 260), (300, 40, 80, 80)];
        let original = page(255, &blocks);
        assert!(distance(&original, &original.resize_exact(200, 150, FilterType::Lanczos3)) <= 6);
        assert!(distance(&original, &page(200, &blocks)) <= 6);
    }

    #[test]
    fn phash_of_flat_images_is_zero() {
        for brightness in [40, 128, 255] {
            assert_eq!(compute_phash(&page(brightness, &[])), 0);
        }
    }
}
