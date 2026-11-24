use std::io::Cursor;

use base64::Engine;
use image::{DynamicImage, ImageDecoder, ImageFormat, ImageReader, Limits};
use image::{codecs::jpeg::JpegEncoder, imageops::FilterType};

use crate::config::ImageResizeLimits;
use crate::core::turn::ImageInputError;

pub(crate) const MAX_IMAGE_BYTES: usize = 20 * 1024 * 1024;
const MODEL_IMAGE_EDGE: u32 = 2_000;
const MODEL_IMAGE_BASE64_BYTES: usize = 9 * 1024 * 1024 / 2;
const DEFAULT_JPEG_QUALITY: u8 = 80;
const FALLBACK_JPEG_QUALITIES: [u8; 4] = [85, 70, 55, 40];
const MAX_DECODE_EDGE: u32 = 16_384;
const MAX_DECODE_BYTES: u64 = 256 * 1024 * 1024;

pub(crate) struct ReadImage {
    pub(crate) data: String,
    pub(crate) mime_type: &'static str,
    pub(crate) original_size: (u32, u32),
    pub(crate) size: (u32, u32),
}

pub(crate) fn read_image_format(bytes: &[u8]) -> Option<ImageFormat> {
    let format = image::guess_format(bytes).ok()?;
    // Short signatures like BMP's "BM" can also start a text file.
    if !is_supported_image_mime_type(format.to_mime_type())
        && !bytes.contains(&0)
        && std::str::from_utf8(bytes).is_ok()
    {
        return None;
    }
    Some(format)
}

pub(crate) fn prepare_read_image(
    bytes: &[u8],
    format: ImageFormat,
    resize: Option<ImageResizeLimits>,
) -> anyhow::Result<ReadImage> {
    let mut reader = ImageReader::with_format(Cursor::new(bytes), format);
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_DECODE_EDGE);
    limits.max_image_height = Some(MAX_DECODE_EDGE);
    limits.max_alloc = Some(MAX_DECODE_BYTES);
    reader.limits(limits.clone());
    let mut decoder = reader.into_decoder()?;
    limits.reserve(decoder.total_bytes())?;
    decoder.set_limits(limits)?;
    let orientation = decoder.orientation()?;
    let mut image = DynamicImage::from_decoder(decoder)?;
    image.apply_orientation(orientation);
    let original_size = (image.width(), image.height());
    // Follow Pi's utils/image-process.ts: normalize even when auto-resize is off.
    let (mut payload, mut mime_type) = if is_supported_image_mime_type(format.to_mime_type()) {
        (std::borrow::Cow::Borrowed(bytes), format.to_mime_type())
    } else {
        (std::borrow::Cow::Owned(encode_png(&image)?), "image/png")
    };
    let mut size = original_size;
    // Pi's utils/image-resize-core.ts tries encoding changes before shrinking further.
    if let Some(limits) = resize {
        let max_width = limits.max_width.unwrap_or(MODEL_IMAGE_EDGE);
        let max_height = limits.max_height.unwrap_or(MODEL_IMAGE_EDGE);
        let budget = limits.max_base64_bytes.unwrap_or(MODEL_IMAGE_BASE64_BYTES);
        let quality = limits.jpeg_quality.unwrap_or(DEFAULT_JPEG_QUALITY);
        anyhow::ensure!(
            max_width > 0 && max_height > 0,
            "invalid image dimension limit"
        );
        if size.0 > max_width || size.1 > max_height || !fits_model_budget(&payload, budget) {
            let mut resized = image.resize(
                size.0.min(max_width),
                size.1.min(max_height),
                FilterType::Lanczos3,
            );
            loop {
                size = (resized.width(), resized.height());
                if let Some((bytes, mime)) = compress_image(&resized, budget, quality)? {
                    payload = std::borrow::Cow::Owned(bytes);
                    mime_type = mime;
                    break;
                }
                anyhow::ensure!(size != (1, 1), "image exceeds the model's attachment limit");
                resized = image.resize_exact(
                    (size.0 * 3 / 4).max(1),
                    (size.1 * 3 / 4).max(1),
                    FilterType::Lanczos3,
                );
            }
        }
    }
    Ok(ReadImage {
        data: encode_base64(&payload),
        mime_type,
        original_size,
        size,
    })
}

fn compress_image(
    image: &DynamicImage,
    budget: usize,
    quality: u8,
) -> image::ImageResult<Option<(Vec<u8>, &'static str)>> {
    let png = encode_png(image)?;
    let rgb = image.to_rgb8();
    let mut jpeg = Vec::new();
    let qualities = std::iter::once(quality).chain(
        FALLBACK_JPEG_QUALITIES
            .into_iter()
            .filter(|&fallback| fallback != quality),
    );
    let mut png = Some(png);
    for quality in qualities {
        jpeg.clear();
        JpegEncoder::new_with_quality(&mut jpeg, quality).encode_image(&rgb)?;
        if let Some(png) = png.take()
            && png.len() <= jpeg.len()
            && fits_model_budget(&png, budget)
        {
            return Ok(Some((png, "image/png")));
        }
        if fits_model_budget(&jpeg, budget) {
            return Ok(Some((jpeg, "image/jpeg")));
        }
    }
    Ok(None)
}

fn encode_png(image: &DynamicImage) -> image::ImageResult<Vec<u8>> {
    let mut png = Cursor::new(Vec::new());
    image.write_to(&mut png, ImageFormat::Png)?;
    Ok(png.into_inner())
}

fn fits_model_budget(bytes: &[u8], budget: usize) -> bool {
    bytes.len().div_ceil(3) * 4 < budget
}

pub(crate) fn encode_base64(bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

pub(crate) fn validate_base64_image(data: &str, mime_type: &str) -> Result<(), ImageInputError> {
    if !is_supported_image_mime_type(mime_type) {
        return Err(ImageInputError::UnsupportedMimeType {
            mime_type: mime_type.to_string(),
        });
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(data)
        .map_err(|source| ImageInputError::InvalidBase64 { source })?;
    if bytes.len() > MAX_IMAGE_BYTES {
        return Err(ImageInputError::TooLarge {
            actual_bytes: bytes.len(),
            max_bytes: MAX_IMAGE_BYTES,
        });
    }
    let detected = detect_image_mime_type(&bytes);
    if detected != Some(mime_type) {
        return Err(ImageInputError::MimeTypeMismatch {
            declared: mime_type.to_string(),
            detected: detected.map(ToString::to_string),
        });
    }
    Ok(())
}

pub(crate) fn is_supported_image_mime_type(mime_type: &str) -> bool {
    matches!(
        mime_type,
        "image/jpeg" | "image/png" | "image/gif" | "image/webp"
    )
}

pub(crate) fn detect_image_mime_type(data: &[u8]) -> Option<&'static str> {
    if data.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if data.starts_with(b"\xff\xd8\xff") {
        Some("image/jpeg")
    } else if data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if data.len() >= 12 && &data[..4] == b"RIFF" && &data[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::ImageEncoder;

    #[test]
    fn read_image_uses_exif_dimensions() {
        let mut jpeg = Vec::new();
        let mut encoder = JpegEncoder::new(&mut jpeg);
        // Little-endian TIFF with a single EXIF orientation tag (90 degrees).
        encoder
            .set_exif_metadata(
                b"II\x2a\0\x08\0\0\0\x01\0\x12\x01\x03\0\x01\0\0\0\x06\0\0\0\0\0\0\0".to_vec(),
            )
            .unwrap();
        encoder.encode_image(&image::RgbImage::new(40, 20)).unwrap();
        let mut settings = ImageResizeLimits::default();
        settings.max_width = Some(20);
        let prepared = prepare_read_image(&jpeg, ImageFormat::Jpeg, Some(settings)).unwrap();
        assert_eq!(prepared.size, (20, 40));
        assert_eq!(prepared.data, encode_base64(&jpeg));

        settings.max_height = Some(20);
        let prepared = prepare_read_image(&jpeg, ImageFormat::Jpeg, Some(settings)).unwrap();
        assert_eq!(prepared.original_size, (20, 40));
        assert_eq!(prepared.size, (10, 20));
    }

    #[test]
    fn dimensions_depend_on_auto_resize() {
        let png = encode_png(&DynamicImage::new_rgb8(4000, 1)).unwrap();
        let limited =
            prepare_read_image(&png, ImageFormat::Png, Some(ImageResizeLimits::default())).unwrap();
        assert_eq!(limited.size, (2000, 1));

        let unmodified = prepare_read_image(&png, ImageFormat::Png, None).unwrap();
        assert_eq!(unmodified.size, (4000, 1));
        assert_eq!(unmodified.data, encode_base64(&png));
    }

    #[test]
    fn read_converts_bmp_without_resizing() {
        let image = DynamicImage::new_rgb8(4, 2);
        let mut bmp = Cursor::new(Vec::new());
        image.write_to(&mut bmp, ImageFormat::Bmp).unwrap();
        assert_eq!(read_image_format(bmp.get_ref()), Some(ImageFormat::Bmp));
        assert_eq!(read_image_format(b"BMP format notes"), None);
        let prepared = prepare_read_image(bmp.get_ref(), ImageFormat::Bmp, None).unwrap();
        assert_eq!(prepared.size, (4, 2));
        assert_eq!(prepared.mime_type, "image/png");
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(prepared.data)
            .unwrap();
        assert_eq!(
            image::load_from_memory_with_format(&bytes, ImageFormat::Png).unwrap(),
            image
        );
    }

    #[test]
    fn read_image_tries_lower_jpeg_quality_before_resizing() {
        let mut seed = 1_u32;
        let image = image::RgbImage::from_fn(96, 64, |_, _| {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            let [r, g, b, _] = seed.to_le_bytes();
            image::Rgb([r, g, b])
        });
        let mut jpeg = Vec::new();
        JpegEncoder::new_with_quality(&mut jpeg, 70)
            .encode_image(&image)
            .unwrap();
        let fallback = encode_base64(&jpeg);
        let png = encode_png(&image.into()).unwrap();
        let mut settings = ImageResizeLimits::default();
        settings.max_base64_bytes = Some(fallback.len() + 1);
        let prepared = prepare_read_image(&png, ImageFormat::Png, Some(settings)).unwrap();
        assert_eq!(prepared.size, (96, 64));
        assert_eq!(prepared.mime_type, "image/jpeg");
        assert!(prepared.data.len() <= fallback.len());

        settings.max_base64_bytes = Some(fallback.len());
        let prepared = prepare_read_image(&png, ImageFormat::Png, Some(settings)).unwrap();
        assert_eq!(prepared.size, (96, 64));
        assert!(prepared.data.len() < fallback.len());
    }

    #[test]
    fn read_image_shrinks_until_budget_or_single_pixel() {
        let png = encode_png(&DynamicImage::new_rgb8(128, 64)).unwrap();
        let budget = encode_base64(&encode_png(&DynamicImage::new_rgb8(1, 1)).unwrap()).len() + 1;
        let mut settings = ImageResizeLimits::default();
        settings.max_base64_bytes = Some(budget);
        let prepared = prepare_read_image(&png, ImageFormat::Png, Some(settings)).unwrap();
        assert!(prepared.size.0 < 128 && prepared.size.1 < 64);
        assert!(prepared.data.len() < budget);

        settings.max_base64_bytes = Some(4);
        assert!(prepare_read_image(&png, ImageFormat::Png, Some(settings)).is_err());
    }
}
