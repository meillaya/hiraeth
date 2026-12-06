//! Responsive WebP/JPEG variant rendering for cached cover originals.
//!
//! Variants are rendered at 200, 400, and 800 CSS pixels wide, preserving the
//! source aspect ratio and never upscaling. Each file name embeds its own
//! content hash, so a changed rendering gets a new immutable URL. Decoding is
//! bounded before allocation: only PNG, JPEG, GIF, and WebP magic are accepted,
//! and source bytes, dimensions, pixel count, and decoded bytes are capped.

use std::fmt;
use std::fs::File;
use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};

use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use image::{DynamicImage, ImageFormat, ImageReader, Limits};

use crate::cache::{CacheError, CoverCache, sha256_hex};

/// Requested responsive widths.
pub const VARIANT_WIDTHS: [u32; 3] = [200, 400, 800];

/// Output formats for every width.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum VariantFormat {
    WebP,
    Jpeg,
}

impl VariantFormat {
    pub const ALL: [Self; 2] = [Self::WebP, Self::Jpeg];

    #[must_use]
    pub fn extension(self) -> &'static str {
        match self {
            Self::WebP => "webp",
            Self::Jpeg => "jpg",
        }
    }

    #[must_use]
    pub fn mime_type(self) -> &'static str {
        match self {
            Self::WebP => "image/webp",
            Self::Jpeg => "image/jpeg",
        }
    }
}

/// Decode and encode limits for one source image.
#[derive(Debug, Clone, PartialEq)]
pub struct VariantLimits {
    pub max_source_bytes: usize,
    pub max_dimension: u32,
    pub max_pixels: u64,
    pub max_decoded_bytes: u64,
    pub jpeg_quality: u8,
    pub webp_quality: f32,
}

impl Default for VariantLimits {
    fn default() -> Self {
        Self {
            max_source_bytes: 40 * 1024 * 1024,
            max_dimension: 12_000,
            max_pixels: 40_000_000,
            max_decoded_bytes: 256 * 1024 * 1024,
            jpeg_quality: 82,
            webp_quality: 82.0,
        }
    }
}

/// Errors raised while validating, decoding, or encoding a cover.
#[derive(Debug)]
pub enum VariantError {
    EmptySource,
    SourceTooLarge {
        bytes: usize,
        limit: usize,
    },
    UnsupportedFormat,
    Corrupt(String),
    DimensionsTooLarge {
        width: u32,
        height: u32,
    },
    DecodedTooLarge {
        bytes: u64,
        limit: u64,
    },
    Encode(String),
    Cache(CacheError),
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
}

impl fmt::Display for VariantError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptySource => f.write_str("cover source image is empty"),
            Self::SourceTooLarge { bytes, limit } => {
                write!(f, "cover source is {bytes} bytes, limit is {limit}")
            }
            Self::UnsupportedFormat => {
                f.write_str("cover source format is not PNG, JPEG, GIF, or WebP")
            }
            Self::Corrupt(reason) => write!(f, "cover source is corrupt: {reason}"),
            Self::DimensionsTooLarge { width, height } => {
                write!(
                    f,
                    "cover dimensions {width}x{height} exceed the decode limit"
                )
            }
            Self::DecodedTooLarge { bytes, limit } => {
                write!(f, "decoded cover is {bytes} bytes, limit is {limit}")
            }
            Self::Encode(reason) => write!(f, "cover variant encoding failed: {reason}"),
            Self::Cache(error) => write!(f, "cover cache write failed: {error}"),
            Self::Io { path, source } => {
                write!(f, "cover I/O at {}: {source}", path.display())
            }
        }
    }
}

impl std::error::Error for VariantError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Cache(error) => Some(error),
            Self::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}

impl From<CacheError> for VariantError {
    fn from(error: CacheError) -> Self {
        Self::Cache(error)
    }
}

/// One rendered, atomically stored variant.
#[derive(Debug, Clone, PartialEq)]
pub struct CoverVariant {
    pub format: VariantFormat,
    /// The responsive breakpoint this variant was rendered for.
    pub requested_width: u32,
    /// Actual output width; equals `requested_width` unless the source is narrower.
    pub width: u32,
    pub height: u32,
    pub sha256: String,
    pub bytes: u64,
    pub name: String,
    pub path: PathBuf,
    pub public_url: String,
    pub object_key: String,
    pub written: bool,
}

/// Renders the full 200/400/800 WebP + JPEG set with default limits.
pub fn generate_variants(
    cache: &CoverCache,
    source_url: &str,
    source_bytes: &[u8],
) -> Result<Vec<CoverVariant>, VariantError> {
    generate_variants_with_limits(cache, source_url, source_bytes, &VariantLimits::default())
}

/// Renders the full variant set with explicit decode/encode limits.
pub fn generate_variants_with_limits(
    cache: &CoverCache,
    source_url: &str,
    source_bytes: &[u8],
    limits: &VariantLimits,
) -> Result<Vec<CoverVariant>, VariantError> {
    if source_bytes.is_empty() {
        return Err(VariantError::EmptySource);
    }
    if source_bytes.len() > limits.max_source_bytes {
        return Err(VariantError::SourceTooLarge {
            bytes: source_bytes.len(),
            limit: limits.max_source_bytes,
        });
    }

    let source_key = cache.content_key(source_url)?;
    let source = inspect(source_bytes, limits)?;
    let decoded = decode(source_bytes, source.format, limits)?;
    let mut variants = Vec::with_capacity(VARIANT_WIDTHS.len() * VariantFormat::ALL.len());

    for requested_width in VARIANT_WIDTHS {
        let (width, height) = target_dimensions(decoded.width(), decoded.height(), requested_width);
        let resized = decoded.resize_exact(width, height, FilterType::Lanczos3);

        for format in VariantFormat::ALL {
            let bytes = encode(&resized, format, limits)?;
            let content_hash = sha256_hex(&bytes);
            let name = CoverCache::variant_name(
                &source_key,
                requested_width,
                &content_hash,
                format.extension(),
            )?;
            let file = cache.write_named(&name, &bytes)?;
            variants.push(CoverVariant {
                format,
                requested_width,
                width,
                height,
                sha256: content_hash,
                bytes: bytes.len() as u64,
                name,
                path: file.path,
                public_url: file.public_url,
                object_key: file.object_key,
                written: file.written,
            });
        }
    }

    Ok(variants)
}

/// Reads a bounded original from disk and renders its variants.
pub fn generate_variants_from_path(
    cache: &CoverCache,
    source_url: &str,
    source_path: &Path,
) -> Result<Vec<CoverVariant>, VariantError> {
    generate_variants_from_path_with_limits(
        cache,
        source_url,
        source_path,
        &VariantLimits::default(),
    )
}

/// Reads a bounded original from disk and renders its variants with explicit limits.
pub fn generate_variants_from_path_with_limits(
    cache: &CoverCache,
    source_url: &str,
    source_path: &Path,
    limits: &VariantLimits,
) -> Result<Vec<CoverVariant>, VariantError> {
    let bytes = read_bounded(source_path, limits.max_source_bytes)?;
    generate_variants_with_limits(cache, source_url, &bytes, limits)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SourceFormat {
    Png,
    Jpeg,
    Gif,
    WebP,
}

impl SourceFormat {
    fn image_format(self) -> ImageFormat {
        match self {
            Self::Png => ImageFormat::Png,
            Self::Jpeg => ImageFormat::Jpeg,
            Self::Gif => ImageFormat::Gif,
            Self::WebP => ImageFormat::WebP,
        }
    }
}

fn inspect(bytes: &[u8], limits: &VariantLimits) -> Result<DecodedSource, VariantError> {
    let format = validate_magic(bytes)?;
    // Header-only pass. The decoder limits are applied after our own
    // dimension/pixel checks so an oversized header is reported as a limit
    // violation rather than a generic decode error.
    let reader = ImageReader::with_format(Cursor::new(bytes), format.image_format());
    let (width, height) = reader
        .into_dimensions()
        .map_err(|error| VariantError::Corrupt(error.to_string()))?;
    validate_dimensions(width, height, limits)?;
    Ok(DecodedSource { format })
}

#[derive(Debug, Clone, Copy)]
struct DecodedSource {
    format: SourceFormat,
}

fn decode(
    bytes: &[u8],
    format: SourceFormat,
    limits: &VariantLimits,
) -> Result<DynamicImage, VariantError> {
    let reader = limited_reader(bytes, format, limits);
    reader
        .decode()
        .map_err(|error| VariantError::Corrupt(error.to_string()))
}

fn limited_reader<'a>(
    bytes: &'a [u8],
    format: SourceFormat,
    limits: &VariantLimits,
) -> ImageReader<Cursor<&'a [u8]>> {
    let mut reader = ImageReader::with_format(Cursor::new(bytes), format.image_format());
    let mut image_limits = Limits::default();
    image_limits.max_image_width = Some(limits.max_dimension);
    image_limits.max_image_height = Some(limits.max_dimension);
    image_limits.max_alloc = Some(limits.max_decoded_bytes);
    reader.limits(image_limits);
    reader
}

fn validate_magic(bytes: &[u8]) -> Result<SourceFormat, VariantError> {
    const PNG: &[u8] = b"\x89PNG\r\n\x1a\n";
    const JPEG: &[u8] = b"\xff\xd8\xff";

    if bytes.starts_with(PNG) {
        return Ok(SourceFormat::Png);
    }
    if bytes.starts_with(JPEG) {
        return Ok(SourceFormat::Jpeg);
    }
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        return Ok(SourceFormat::Gif);
    }
    if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Ok(SourceFormat::WebP);
    }

    if bytes.starts_with(b"\x89PNG\r\n\x1a") || bytes.starts_with(b"GIF8") {
        return Err(VariantError::Corrupt(
            "truncated image signature".to_owned(),
        ));
    }
    if bytes.starts_with(b"RIFF") {
        return Err(VariantError::Corrupt("truncated WebP header".to_owned()));
    }

    Err(VariantError::UnsupportedFormat)
}

fn validate_dimensions(
    width: u32,
    height: u32,
    limits: &VariantLimits,
) -> Result<(), VariantError> {
    let pixels = u64::from(width).saturating_mul(u64::from(height));
    if width == 0
        || height == 0
        || width > limits.max_dimension
        || height > limits.max_dimension
        || pixels > limits.max_pixels
    {
        return Err(VariantError::DimensionsTooLarge { width, height });
    }

    let decoded_bytes = pixels.saturating_mul(4);
    if decoded_bytes > limits.max_decoded_bytes {
        return Err(VariantError::DecodedTooLarge {
            bytes: decoded_bytes,
            limit: limits.max_decoded_bytes,
        });
    }
    Ok(())
}

fn target_dimensions(source_width: u32, source_height: u32, requested_width: u32) -> (u32, u32) {
    let width = requested_width.min(source_width).max(1);
    let height = ((u64::from(source_height) * u64::from(width) + u64::from(source_width) / 2)
        / u64::from(source_width))
    .max(1);
    (
        width,
        u32::try_from(height)
            .unwrap_or(u32::MAX)
            .min(source_height.max(1)),
    )
}

fn encode(
    image: &DynamicImage,
    format: VariantFormat,
    limits: &VariantLimits,
) -> Result<Vec<u8>, VariantError> {
    match format {
        VariantFormat::WebP => {
            let rgba = DynamicImage::ImageRgba8(image.to_rgba8());
            let encoder = webp::Encoder::from_image(&rgba)
                .map_err(|reason| VariantError::Encode(reason.to_owned()))?;
            let quality = limits.webp_quality.clamp(0.0, 100.0);
            let memory = encoder
                .encode_simple(false, quality)
                .map_err(|error| VariantError::Encode(format!("{error:?}")))?;
            Ok(memory.to_vec())
        }
        VariantFormat::Jpeg => {
            let quality = limits.jpeg_quality.clamp(1, 100);
            let mut bytes = Vec::new();
            let mut encoder = JpegEncoder::new_with_quality(&mut bytes, quality);
            let rgb = image.to_rgb8();
            encoder
                .encode_image(&rgb)
                .map_err(|error| VariantError::Encode(error.to_string()))?;
            Ok(bytes)
        }
    }
}

fn read_bounded(path: &Path, max_bytes: usize) -> Result<Vec<u8>, VariantError> {
    let file = File::open(path).map_err(|source| VariantError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let mut bytes = Vec::new();
    file.take(max_bytes as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|source| VariantError::Io {
            path: path.to_path_buf(),
            source,
        })?;
    if bytes.len() > max_bytes {
        return Err(VariantError::SourceTooLarge {
            bytes: bytes.len(),
            limit: max_bytes,
        });
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{ImageBuffer, Rgb, RgbImage};
    use std::io::Cursor;
    use tempfile::tempdir;

    const SOURCE: &str = "https://covers.example.test/fixture-cover.png";

    fn image_bytes(width: u32, height: u32, format: ImageFormat) -> Vec<u8> {
        let image: RgbImage = ImageBuffer::from_fn(width, height, |x, y| {
            Rgb([(x % 251) as u8, (y % 241) as u8, ((x + y) % 239) as u8])
        });
        let mut cursor = Cursor::new(Vec::new());
        DynamicImage::ImageRgb8(image)
            .write_to(&mut cursor, format)
            .expect("encode fixture");
        cursor.into_inner()
    }

    fn dimensions(bytes: &[u8]) -> (u32, u32) {
        ImageReader::new(Cursor::new(bytes))
            .with_guessed_format()
            .unwrap()
            .into_dimensions()
            .unwrap()
    }

    #[test]
    fn renders_six_variants_with_expected_dimensions() {
        let root = tempdir().unwrap();
        let cache = CoverCache::new(root.path());
        let variants =
            generate_variants(&cache, SOURCE, &image_bytes(800, 1200, ImageFormat::Png)).unwrap();

        assert_eq!(variants.len(), 6);
        for variant in &variants {
            assert_eq!(
                variant.height,
                match variant.requested_width {
                    200 => 300,
                    400 => 600,
                    800 => 1200,
                    _ => unreachable!(),
                }
            );
            assert_eq!(variant.width, variant.requested_width);
            assert!(variant.bytes > 0);
            let bytes = std::fs::read(&variant.path).unwrap();
            assert_eq!(bytes.len() as u64, variant.bytes);
            match variant.format {
                VariantFormat::WebP => {
                    assert_eq!(&bytes[..4], b"RIFF");
                    assert_eq!(&bytes[8..12], b"WEBP");
                }
                VariantFormat::Jpeg => assert_eq!(&bytes[..3], b"\xff\xd8\xff"),
            }
            assert_eq!(sha256_hex(&bytes), variant.sha256);
            assert_eq!(dimensions(&bytes), (variant.width, variant.height));
            assert_eq!(
                variant.public_url,
                format!("/covers/cache/{}", variant.name)
            );
            assert_eq!(variant.object_key, format!("covers/cache/{}", variant.name));
        }
        assert_eq!(cache.list_files().unwrap().len(), 6);
    }

    #[test]
    fn regeneration_is_idempotent_and_deterministic() {
        let root = tempdir().unwrap();
        let cache = CoverCache::new(root.path());
        let source = image_bytes(800, 1200, ImageFormat::Png);

        let first = generate_variants(&cache, SOURCE, &source).unwrap();
        let second = generate_variants(&cache, SOURCE, &source).unwrap();

        assert_eq!(
            first
                .iter()
                .map(|variant| &variant.name)
                .collect::<Vec<_>>(),
            second
                .iter()
                .map(|variant| &variant.name)
                .collect::<Vec<_>>()
        );
        assert!(first.iter().all(|variant| variant.written));
        assert!(second.iter().all(|variant| !variant.written));
        assert_eq!(cache.list_files().unwrap().len(), 6);
    }

    #[test]
    fn accepts_jpeg_sources_and_preserves_aspect_ratio() {
        let root = tempdir().unwrap();
        let cache = CoverCache::new(root.path());
        let variants =
            generate_variants(&cache, SOURCE, &image_bytes(640, 960, ImageFormat::Jpeg)).unwrap();

        assert_eq!(variants.len(), 6);
        assert!(variants.iter().any(|variant| {
            variant.requested_width == 400
                && variant.width == 400
                && variant.height == 600
                && variant.format == VariantFormat::Jpeg
        }));
    }

    #[test]
    fn does_not_upscale_a_narrow_source() {
        let root = tempdir().unwrap();
        let cache = CoverCache::new(root.path());
        let variants =
            generate_variants(&cache, SOURCE, &image_bytes(320, 480, ImageFormat::Png)).unwrap();

        for variant in &variants {
            assert!(variant.width <= 320);
            assert_eq!(variant.width, 320.min(variant.requested_width));
            assert_eq!(variant.height, variant.width * 3 / 2);
        }
    }

    #[test]
    fn rejects_unsupported_and_corrupt_sources() {
        let root = tempdir().unwrap();
        let cache = CoverCache::new(root.path());

        assert!(matches!(
            generate_variants(&cache, SOURCE, b"BM not an accepted image"),
            Err(VariantError::UnsupportedFormat)
        ));
        assert!(matches!(
            generate_variants(&cache, SOURCE, b""),
            Err(VariantError::EmptySource)
        ));
        assert!(matches!(
            generate_variants(&cache, SOURCE, b"\x89PNG\r\n\x1a\n"),
            Err(VariantError::Corrupt(_))
        ));

        let mut truncated = image_bytes(800, 1200, ImageFormat::Png);
        truncated.truncate(truncated.len() / 2);
        assert!(matches!(
            generate_variants(&cache, SOURCE, &truncated),
            Err(VariantError::Corrupt(_))
        ));
        assert!(cache.list_files().unwrap().is_empty());
    }

    #[test]
    fn rejects_image_bombs_before_decoding() {
        let root = tempdir().unwrap();
        let cache = CoverCache::new(root.path());
        let source = image_bytes(64, 64, ImageFormat::Png);

        let tiny_bytes = VariantLimits {
            max_source_bytes: 32,
            ..VariantLimits::default()
        };
        assert!(matches!(
            generate_variants_with_limits(&cache, SOURCE, &source, &tiny_bytes),
            Err(VariantError::SourceTooLarge { .. })
        ));

        let tiny_dimensions = VariantLimits {
            max_dimension: 32,
            ..VariantLimits::default()
        };
        assert!(matches!(
            generate_variants_with_limits(&cache, SOURCE, &source, &tiny_dimensions),
            Err(VariantError::DecodedTooLarge { .. } | VariantError::DimensionsTooLarge { .. })
        ));

        let tiny_pixels = VariantLimits {
            max_pixels: 100,
            ..VariantLimits::default()
        };
        assert!(matches!(
            generate_variants_with_limits(&cache, SOURCE, &source, &tiny_pixels),
            Err(VariantError::DimensionsTooLarge { .. })
        ));
        assert!(cache.list_files().unwrap().is_empty());
    }

    #[test]
    fn reads_bounded_originals_from_disk() {
        let root = tempdir().unwrap();
        let cache = CoverCache::new(root.path());
        let source_path = root.path().join("original.png");
        let bytes = image_bytes(800, 1200, ImageFormat::Png);
        std::fs::write(&source_path, &bytes).unwrap();

        let variants = generate_variants_from_path(&cache, SOURCE, &source_path).unwrap();
        assert_eq!(variants.len(), 6);
        assert_eq!(
            bytes.len() as u64,
            std::fs::metadata(&source_path).unwrap().len()
        );
    }
}
