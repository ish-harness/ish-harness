//! Image validation before sending (plan B.6): the format is read from the bytes, the image is
//! decoded, converted when the provider does not accept it (and for grayscale or CMYK JPEGs) to
//! RGB PNG, and scaled down when it is over the provider's size limit. To a model that takes no
//! images an image becomes a text note.

use crate::limits::{ImageLimits, UNKNOWN_IMAGE_MAX_BYTES, UNKNOWN_IMAGE_MAX_EDGE_PX};
use crate::wire::{WireMessage, WirePart};
use base64::Engine as _;
use image::{DynamicImage, ImageFormat};
use std::io::Cursor;

const ALL_FORMATS: &[&str] = &["png", "jpeg", "gif", "webp"];

/// The limits images are held to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImagePolicy {
    /// Image input is on.
    pub enabled: bool,
    pub max_edge_px: u32,
    pub max_bytes: u64,
    pub accepted_formats: &'static [&'static str],
}

impl ImagePolicy {
    /// From the table's image limits (`None`: 2,048 px on the longest side and 5 MB, every
    /// common format accepted).
    pub fn new(enabled: bool, limits: Option<ImageLimits>) -> Self {
        match limits {
            Some(limits) => Self {
                enabled,
                max_edge_px: limits.max_edge_px,
                max_bytes: limits.max_bytes,
                accepted_formats: limits.accepted_formats,
            },
            None => Self {
                enabled,
                max_edge_px: UNKNOWN_IMAGE_MAX_EDGE_PX,
                max_bytes: UNKNOWN_IMAGE_MAX_BYTES,
                accepted_formats: ALL_FORMATS,
            },
        }
    }
}

fn media_type(format: ImageFormat) -> Option<(&'static str, &'static str)> {
    match format {
        ImageFormat::Png => Some(("png", "image/png")),
        ImageFormat::Jpeg => Some(("jpeg", "image/jpeg")),
        ImageFormat::Gif => Some(("gif", "image/gif")),
        ImageFormat::WebP => Some(("webp", "image/webp")),
        _ => None,
    }
}

fn encode_rgb_png(image: &DynamicImage) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    DynamicImage::ImageRgb8(image.to_rgb8())
        .write_to(&mut Cursor::new(&mut out), ImageFormat::Png)
        .map_err(|error| format!("image could not be encoded: {error}"))?;
    Ok(out)
}

/// Validate one image (base64 data) and return the media type and base64 data to send.
/// An image that cannot be decoded is an error: "image could not be decoded: …".
pub fn prepare_image(
    _claimed_media_type: &str,
    data_base64: &str,
    policy: &ImagePolicy,
) -> Result<(String, String), String> {
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(data_base64.trim())
        .map_err(|error| format!("image could not be decoded: invalid base64: {error}"))?;
    let format = image::guess_format(&bytes)
        .map_err(|error| format!("image could not be decoded: {error}"))?;
    let (short, mime) = media_type(format)
        .ok_or_else(|| format!("image could not be decoded: unsupported format {format:?}"))?;
    let decoded = image::load_from_memory_with_format(&bytes, format)
        .map_err(|error| format!("image could not be decoded: {error}"))?;
    let (width, height) = (decoded.width(), decoded.height());
    let longest = width.max(height);
    let accepted = policy.accepted_formats.contains(&short);
    let needs_rgb = format == ImageFormat::Jpeg
        && !matches!(
            decoded.color(),
            image::ColorType::Rgb8 | image::ColorType::Rgb16
        );
    let within = longest <= policy.max_edge_px && (bytes.len() as u64) <= policy.max_bytes;
    if accepted && !needs_rgb && within {
        return Ok((mime.to_string(), data_base64.trim().to_string()));
    }
    // Convert and scale: RGB PNG, scaled down until it fits both limits.
    let mut current = decoded;
    if longest > policy.max_edge_px {
        current = current.resize(
            policy.max_edge_px,
            policy.max_edge_px,
            image::imageops::FilterType::Lanczos3,
        );
    }
    let mut encoded = if accepted && !needs_rgb && format == ImageFormat::Jpeg {
        let mut out = Vec::new();
        DynamicImage::ImageRgb8(current.to_rgb8())
            .write_to(&mut Cursor::new(&mut out), ImageFormat::Jpeg)
            .map_err(|error| format!("image could not be encoded: {error}"))?;
        (out, "image/jpeg")
    } else {
        (encode_rgb_png(&current)?, "image/png")
    };
    let mut guard = 0;
    while (encoded.0.len() as u64) > policy.max_bytes && guard < 12 {
        let (w, h) = (current.width(), current.height());
        let (nw, nh) = (((w as f64) * 0.8) as u32, ((h as f64) * 0.8) as u32);
        if nw == 0 || nh == 0 {
            break;
        }
        current = current.resize(nw, nh, image::imageops::FilterType::Lanczos3);
        encoded = if encoded.1 == "image/jpeg" {
            let mut out = Vec::new();
            DynamicImage::ImageRgb8(current.to_rgb8())
                .write_to(&mut Cursor::new(&mut out), ImageFormat::Jpeg)
                .map_err(|error| format!("image could not be encoded: {error}"))?;
            (out, "image/jpeg")
        } else {
            (encode_rgb_png(&current)?, "image/png")
        };
        guard += 1;
    }
    if (encoded.0.len() as u64) > policy.max_bytes {
        return Err(format!(
            "image could not be decoded: it stays over {} bytes after scaling",
            policy.max_bytes
        ));
    }
    Ok((
        encoded.1.to_string(),
        base64::engine::general_purpose::STANDARD.encode(&encoded.0),
    ))
}

/// The text an image becomes for a model that takes no images (or with images off).
pub fn omitted_note(media_type: &str, data_base64: &str) -> String {
    let bytes = data_base64.len() / 4 * 3;
    format!("[image not shown: this model takes no images ({media_type}, about {bytes} bytes)]")
}

/// Apply the policy to every image of the conversation. Images off: each becomes a text note. A
/// corrupt image becomes a text note naming the decoding error (the loop rejects corrupt images
/// as tool errors when they are returned, with [`prepare_image`]).
pub fn prepare_messages(messages: &[WireMessage], policy: &ImagePolicy) -> Vec<WireMessage> {
    if messages.iter().all(|message| {
        message
            .parts
            .iter()
            .all(|part| !matches!(part, WirePart::Image { .. }))
    }) {
        return messages.to_vec();
    }
    messages
        .iter()
        .map(|message| {
            let mut message = message.clone();
            message.parts = message
                .parts
                .iter()
                .map(|part| match part {
                    WirePart::Image { media_type, data } if !policy.enabled => {
                        WirePart::Text(omitted_note(media_type, data))
                    }
                    WirePart::Image { media_type, data } => {
                        match prepare_image(media_type, data, policy) {
                            Ok((media_type, data)) => WirePart::Image { media_type, data },
                            Err(error) => WirePart::Text(format!("[{error}]")),
                        }
                    }
                    other => other.clone(),
                })
                .collect();
            message
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png(width: u32, height: u32) -> String {
        let image = DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
            width,
            height,
            image::Rgb([200, 30, 30]),
        ));
        let mut out = Vec::new();
        image
            .write_to(&mut Cursor::new(&mut out), ImageFormat::Png)
            .unwrap();
        base64::engine::general_purpose::STANDARD.encode(out)
    }

    fn jpeg_gray(width: u32, height: u32) -> String {
        let image = DynamicImage::ImageLuma8(image::GrayImage::from_pixel(
            width,
            height,
            image::Luma([90]),
        ));
        let mut out = Vec::new();
        image
            .write_to(&mut Cursor::new(&mut out), ImageFormat::Jpeg)
            .unwrap();
        base64::engine::general_purpose::STANDARD.encode(out)
    }

    fn decode_size(data: &str) -> (u32, u32, ImageFormat) {
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(data)
            .unwrap();
        let format = image::guess_format(&bytes).unwrap();
        let image = image::load_from_memory(&bytes).unwrap();
        (image.width(), image.height(), format)
    }

    #[test]
    fn a_valid_image_within_limits_passes_through_unchanged() {
        let policy = ImagePolicy::new(true, None);
        let data = png(64, 32);
        let (mime, out) = prepare_image("image/png", &data, &policy).unwrap();
        assert_eq!(mime, "image/png");
        assert_eq!(out, data);
    }

    #[test]
    fn the_format_comes_from_the_bytes_not_the_claimed_type() {
        let policy = ImagePolicy::new(true, None);
        let (mime, _) = prepare_image("image/jpeg", &png(8, 8), &policy).unwrap();
        assert_eq!(mime, "image/png");
    }

    #[test]
    fn an_image_over_the_longest_side_is_scaled_down() {
        let policy = ImagePolicy::new(true, None);
        let (_, out) = prepare_image("image/png", &png(4096, 1024), &policy).unwrap();
        let (w, h, _) = decode_size(&out);
        assert_eq!(w, 2048);
        assert_eq!(h, 512);
    }

    #[test]
    fn a_grayscale_jpeg_becomes_an_rgb_png() {
        let policy = ImagePolicy::new(true, None);
        let (mime, out) = prepare_image("image/jpeg", &jpeg_gray(16, 16), &policy).unwrap();
        assert_eq!(mime, "image/png");
        assert_eq!(decode_size(&out).2, ImageFormat::Png);
    }

    #[test]
    fn a_format_the_provider_does_not_accept_is_converted() {
        const ONLY_JPEG: &[&str] = &["jpeg"];
        let policy = ImagePolicy {
            enabled: true,
            max_edge_px: 2048,
            max_bytes: 5 << 20,
            accepted_formats: ONLY_JPEG,
        };
        let (mime, _) = prepare_image("image/png", &png(8, 8), &policy).unwrap();
        assert_eq!(mime, "image/png");
    }

    #[test]
    fn a_corrupt_image_is_an_error_naming_the_decoding_failure() {
        let policy = ImagePolicy::new(true, None);
        let bad = base64::engine::general_purpose::STANDARD.encode(b"not an image at all");
        let error = prepare_image("image/png", &bad, &policy).unwrap_err();
        assert!(error.starts_with("image could not be decoded"), "{error}");
        let error = prepare_image("image/png", "!!!", &policy).unwrap_err();
        assert!(error.starts_with("image could not be decoded"), "{error}");
    }

    #[test]
    fn images_off_become_a_text_note() {
        let policy = ImagePolicy::new(false, None);
        let messages =
            vec![
                WireMessage::text("tool", "read x.png 8x8").with_part(WirePart::Image {
                    media_type: "image/png".into(),
                    data: png(8, 8),
                }),
            ];
        let prepared = prepare_messages(&messages, &policy);
        assert_eq!(prepared[0].images().count(), 0);
        assert!(prepared[0].text_content().contains("image not shown"));
    }
}
