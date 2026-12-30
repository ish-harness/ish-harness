//! Image validation before sending: the format is read from the bytes, the image is
//! decoded, converted when the provider does not accept it (and for grayscale or CMYK JPEGs) to
//! RGB PNG, and scaled down when it is over the provider's size limit. To a model that takes no
//! images an image becomes a text note.

use crate::limits::{ImageLimits, UNKNOWN_IMAGE_MAX_BYTES, UNKNOWN_IMAGE_MAX_EDGE_PX};
use crate::wire::{WireMessage, WirePart};
use base64::Engine as _;
use image::{DynamicImage, ImageFormat};
use std::io::Cursor;
use std::time::{Duration, Instant};

const ALL_FORMATS: &[&str] = &["png", "jpeg", "gif", "webp"];

/// The limits images are held to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImagePolicy {
    /// Image input is on.
    pub enabled: bool,
    pub max_edge_px: u32,
    pub max_bytes: u64,
    pub accepted_formats: &'static [&'static str],
    /// The most images one request may carry; `None`: no known limit.
    pub max_images: Option<u32>,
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
                max_images: limits.max_images_per_request,
            },
            None => Self {
                enabled,
                max_edge_px: UNKNOWN_IMAGE_MAX_EDGE_PX,
                max_bytes: UNKNOWN_IMAGE_MAX_BYTES,
                accepted_formats: ALL_FORMATS,
                max_images: None,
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

/// The outcome of preparing one image: the image as it came, converted data, or an error.
#[derive(Clone)]
enum Prepared {
    AsIs(&'static str),
    Converted(&'static str, std::sync::Arc<str>),
    Failed(String),
}

/// How many prepared images are remembered. Every model call sends the whole history again, so
/// without it each image would be decoded (and converted) again on every call of the run.
const PREPARED_CACHE_ENTRIES: usize = 64;
/// The most the remembered conversions take together.
const PREPARED_CACHE_BYTES: usize = 32 * 1024 * 1024;
/// An image not asked for this long is forgotten when the cache is next used.
const PREPARED_CACHE_IDLE: Duration = Duration::from_secs(10 * 60);

#[derive(Default)]
struct PreparedCache {
    hasher: std::collections::hash_map::RandomState,
    entries: std::collections::HashMap<u64, (Prepared, Instant)>,
    /// The keys, the one unused longest first.
    order: std::collections::VecDeque<u64>,
    bytes: usize,
}

impl Prepared {
    /// The bytes an entry holds besides itself: an image kept as it came holds none.
    fn size(&self) -> usize {
        match self {
            Self::AsIs(_) => 0,
            Self::Converted(_, data) => data.len(),
            Self::Failed(error) => error.len(),
        }
    }
}

impl PreparedCache {
    fn get(&mut self, key: u64, now: Instant) -> Option<Prepared> {
        self.forget_idle(now);
        let (prepared, used) = self.entries.get_mut(&key)?;
        *used = now;
        let prepared = prepared.clone();
        self.order.retain(|other| *other != key);
        self.order.push_back(key);
        Some(prepared)
    }

    fn insert(&mut self, key: u64, prepared: Prepared, now: Instant) {
        self.forget_idle(now);
        let size = prepared.size();
        if size > PREPARED_CACHE_BYTES || self.entries.contains_key(&key) {
            return;
        }
        while self.order.len() >= PREPARED_CACHE_ENTRIES || self.bytes + size > PREPARED_CACHE_BYTES
        {
            self.forget_oldest();
        }
        self.bytes += size;
        self.entries.insert(key, (prepared, now));
        self.order.push_back(key);
    }

    fn forget_idle(&mut self, now: Instant) {
        while self.order.front().is_some_and(|key| {
            self.entries.get(key).is_some_and(|(_, used)| {
                now.saturating_duration_since(*used) >= PREPARED_CACHE_IDLE
            })
        }) {
            self.forget_oldest();
        }
    }

    fn forget_oldest(&mut self) {
        if let Some((prepared, _)) = self
            .order
            .pop_front()
            .and_then(|key| self.entries.remove(&key))
        {
            self.bytes -= prepared.size();
        }
    }
}

fn prepared_cache() -> &'static std::sync::Mutex<PreparedCache> {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<PreparedCache>> = std::sync::OnceLock::new();
    CACHE.get_or_init(Default::default)
}

#[cfg(test)]
thread_local! {
    /// Images decoded on this thread (tests run on their own threads).
    static DECODES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Validate one image (base64 data) and return the media type and base64 data to send.
/// An image that cannot be decoded is an error: "image could not be decoded: …". The result is
/// remembered per data and policy (a keyed hash of both), so an image already in the history is
/// not decoded again.
pub fn prepare_image(
    claimed_media_type: &str,
    data_base64: &str,
    policy: &ImagePolicy,
) -> Result<(String, String), String> {
    use std::hash::BuildHasher;
    let data = data_base64.trim();
    let key = {
        let mut cache = prepared_cache().lock().unwrap_or_else(|e| e.into_inner());
        let key = cache.hasher.hash_one((
            data,
            policy.enabled,
            policy.max_edge_px,
            policy.max_bytes,
            policy.accepted_formats,
        ));
        if let Some(found) = cache.get(key, Instant::now()) {
            drop(cache);
            return unpack(found, data);
        }
        key
    };
    let prepared = match prepare_image_uncached(claimed_media_type, data, policy) {
        Ok((mime, out)) if out == data => Prepared::AsIs(static_mime(&mime)),
        Ok((mime, out)) => Prepared::Converted(static_mime(&mime), out.into()),
        Err(error) => Prepared::Failed(error),
    };
    prepared_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(key, prepared.clone(), Instant::now());
    unpack(prepared, data)
}

fn static_mime(mime: &str) -> &'static str {
    match mime {
        "image/png" => "image/png",
        "image/jpeg" => "image/jpeg",
        "image/gif" => "image/gif",
        _ => "image/webp",
    }
}

fn unpack(prepared: Prepared, data: &str) -> Result<(String, String), String> {
    match prepared {
        Prepared::AsIs(mime) => Ok((mime.to_string(), data.to_string())),
        Prepared::Converted(mime, out) => Ok((mime.to_string(), out.to_string())),
        Prepared::Failed(error) => Err(error),
    }
}

/// How many colour components the frame of a JPEG has: 1 is grayscale, 3 is colour (YCbCr or RGB), 4 is CMYK or YCCK.
fn jpeg_components(bytes: &[u8]) -> Option<u8> {
    let mut at = 2;
    loop {
        let marker = *bytes.get(at + 1)?;
        match (bytes[at], marker) {
            // a fill byte
            (0xff, 0xff) => at += 1,
            // a marker without a segment
            (0xff, 0x01 | 0xd0..=0xd8) => at += 2,
            // the frame: length, precision, height and width before the count
            (0xff, 0xc0..=0xcf) if !matches!(marker, 0xc4 | 0xc8 | 0xcc) => {
                return bytes.get(at + 9).copied();
            }
            (0xff, _) => {
                let length = bytes.get(at + 2..at + 4)?;
                at += 2 + usize::from(u16::from_be_bytes([length[0], length[1]]));
            }
            _ => return None,
        }
    }
}

fn prepare_image_uncached(
    _claimed_media_type: &str,
    data_base64: &str,
    policy: &ImagePolicy,
) -> Result<(String, String), String> {
    #[cfg(test)]
    DECODES.with(|count| count.set(count.get() + 1));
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
    // The decoded image does not say it: the decoder makes RGB of a CMYK file.
    let needs_rgb = format == ImageFormat::Jpeg && jpeg_components(&bytes) != Some(3);
    let within = longest <= policy.max_edge_px && (bytes.len() as u64) <= policy.max_bytes;
    if accepted && !needs_rgb && within {
        return Ok((mime.to_string(), data_base64.trim().to_string()));
    }
    // Convert and scale, scaled down until it fits both limits: a JPEG the provider accepts stays
    // JPEG; anything else becomes RGB PNG, or RGB JPEG when the provider takes JPEG but not PNG.
    let as_jpeg = if accepted && !needs_rgb && format == ImageFormat::Jpeg {
        true
    } else if policy.accepted_formats.contains(&"png") {
        false
    } else if policy.accepted_formats.contains(&"jpeg") {
        true
    } else {
        return Err(format!(
            "image could not be converted: the provider accepts {}, and ish can produce only png or jpeg",
            policy.accepted_formats.join(", ")
        ));
    };
    let mut current = decoded;
    if longest > policy.max_edge_px {
        current = current.resize(
            policy.max_edge_px,
            policy.max_edge_px,
            image::imageops::FilterType::Lanczos3,
        );
    }
    let mut encoded = if as_jpeg {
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

/// The file each message's image came from, when it is known: the message is the only-image result
/// of a tool call that names a file path. One entry per message.
pub fn image_paths<'a, M>(
    messages: &'a [M],
    calls: impl Fn(&'a M) -> &'a [crate::types::ToolCall],
    call_id: impl Fn(&'a M) -> Option<&'a str>,
    images: impl Fn(&'a M) -> usize,
) -> Vec<Option<String>> {
    let mut paths = std::collections::HashMap::new();
    messages
        .iter()
        .map(|message| {
            // A provider can use an id again in a later turn: the latest call counts.
            for call in calls(message) {
                paths.insert(call.id.as_str(), &call.arguments);
            }
            if images(message) != 1 {
                return None;
            }
            path_argument(paths.get(call_id(message)?)?)
        })
        .collect()
}

/// The path argument of a call on one line, at most 300 characters.
pub fn path_argument(arguments: &serde_json::Value) -> Option<String> {
    let path = ish_data_plane::tool_arguments::PATH_NAMES
        .iter()
        .find_map(|name| arguments.get(*name)?.as_str())?;
    let line: String = path
        .trim()
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(300)
        .collect();
    (!line.is_empty()).then_some(line)
}

/// What a note that replaces an image says about it: type, size and, when known, its file.
pub fn describe_image(media_type: &str, data_base64: &str, path: Option<&str>) -> String {
    let bytes = data_base64.len() / 4 * 3;
    let file = path.map_or(String::new(), |path| format!(", file {path}"));
    format!("{media_type}, about {bytes} bytes{file}")
}

/// The text an image becomes for a model that takes no images (or with images off).
pub fn omitted_note(media_type: &str, data_base64: &str, path: Option<&str>) -> String {
    format!(
        "[image not shown: this model takes no images ({})]",
        describe_image(media_type, data_base64, path)
    )
}

/// Apply the policy to every image of the conversation. Images off: each becomes a text note. A
/// corrupt image becomes a text note naming the decoding error (the loop rejects corrupt images
/// as tool errors when they are returned, with [`prepare_image`]). Of more images than one request
/// may carry, the oldest become text notes.
pub fn prepare_messages(messages: &[WireMessage], policy: &ImagePolicy) -> Vec<WireMessage> {
    if messages.iter().all(|message| {
        message
            .parts
            .iter()
            .all(|part| !matches!(part, WirePart::Image { .. }))
    }) {
        return messages.to_vec();
    }
    let paths = image_paths(
        messages,
        |message| &message.tool_calls,
        |message| message.tool_call_id.as_deref(),
        |message| message.images().count(),
    );
    let mut prepared: Vec<WireMessage> = messages
        .iter()
        .zip(&paths)
        .map(|(message, path)| {
            let path = path.as_deref();
            let mut message = message.clone();
            message.parts = message
                .parts
                .iter()
                .map(|part| match part {
                    WirePart::Image { media_type, data } if !policy.enabled => {
                        WirePart::Text(omitted_note(media_type, data, path))
                    }
                    WirePart::Image { media_type, data } => {
                        match prepare_image(media_type, data, policy) {
                            Ok((media_type, data)) => WirePart::Image { media_type, data },
                            Err(error) => WirePart::Text(match path {
                                Some(path) => format!("[{error} (file {path})]"),
                                None => format!("[{error}]"),
                            }),
                        }
                    }
                    other => other.clone(),
                })
                .collect();
            message
        })
        .collect();
    drop_over_count(&mut prepared, &paths, policy);
    prepared
}

/// Replace the oldest images over the request's limit with text notes.
fn drop_over_count(messages: &mut [WireMessage], paths: &[Option<String>], policy: &ImagePolicy) {
    let Some(max) = policy.max_images else {
        return;
    };
    let count: usize = messages
        .iter()
        .map(|message| message.images().count())
        .sum();
    let mut excess = count.saturating_sub(max as usize);
    for (message, path) in messages.iter_mut().zip(paths) {
        for part in &mut message.parts {
            if excess == 0 {
                return;
            }
            if let WirePart::Image { media_type, data } = part {
                *part = WirePart::Text(format!(
                    "[image not shown: over the limit of {max} images per request ({})]",
                    describe_image(media_type, data, path.as_deref())
                ));
                excess -= 1;
            }
        }
    }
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

    /// Eight by eight pixels of red, in CMYK as image programs write it (an `Adobe` segment, inverted values).
    const CMYK_JPEG: &str = "\
        /9j/7gAOQWRvYmUAZAAAAAAA/9sAQwAICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICA\
        gICAgICAgICAgICAgICAgICAgI/8AAFAgACAAIBAERAAIRAAMRAAQRAP/EABUAAAIAAAAAAAAAAAAAAAAAAAcI/8QA\
        FBABAAAAAAAAAAAAAAAAAAAAAP/aAA4EAQACAAMABAAAPwA/l/L+P7//2Q==";

    #[test]
    fn a_cmyk_jpeg_is_sent_as_rgb() {
        for accepted in [&["png", "jpeg"][..], &["jpeg"]] {
            let policy = ImagePolicy {
                accepted_formats: accepted,
                ..ImagePolicy::new(true, None)
            };
            let (mime, out) = prepare_image("image/jpeg", CMYK_JPEG, &policy).unwrap();
            assert_eq!(mime, format!("image/{}", accepted[0]));
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(out)
                .unwrap();
            if mime == "image/jpeg" {
                assert_eq!(jpeg_components(&bytes), Some(3));
            }
            let image = image::load_from_memory(&bytes).unwrap();
            assert_eq!((image.width(), image.height()), (8, 8));
            assert_eq!(image.color(), image::ColorType::Rgb8);
            let [red, green, blue] = image.to_rgb8().get_pixel(4, 4).0;
            assert!(red > 200 && green < 60 && blue < 60, "{red} {green} {blue}");
        }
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
            max_images: None,
        };
        let (mime, out) = prepare_image("image/png", &png(8, 8), &policy).unwrap();
        assert_eq!(mime, "image/jpeg");
        assert_eq!(decode_size(&out).2, ImageFormat::Jpeg);
        // nothing ish can produce: a clear error
        const ONLY_WEBP: &[&str] = &["webp"];
        let policy = ImagePolicy {
            accepted_formats: ONLY_WEBP,
            ..policy
        };
        let error = prepare_image("image/png", &png(8, 8), &policy).unwrap_err();
        assert!(error.starts_with("image could not be converted"), "{error}");
    }

    #[test]
    fn a_note_in_place_of_an_image_names_its_file() {
        let call = |id: &str, arguments| crate::types::ToolCall {
            id: id.into(),
            name: "read".into(),
            arguments,
        };
        let result = |id: &str, data: &str| {
            WireMessage::tool_result(id, Some("read"), "text").with_part(WirePart::Image {
                media_type: "image/png".into(),
                data: data.into(),
            })
        };
        let messages = [
            WireMessage::text("user", "look").with_part(WirePart::Image {
                media_type: "image/png".into(),
                data: png(8, 8),
            }),
            WireMessage::new("assistant").with_tool_calls(vec![
                call("a", serde_json::json!({"path": "shots/one\n.png"})),
                call("b", serde_json::json!({"file_path": "two.png"})),
            ]),
            result("a", &png(8, 8)),
            result("b", "!!!"),
            // the same id again, now for another file
            WireMessage::new("assistant")
                .with_tool_calls(vec![call("a", serde_json::json!({"path": "three.png"}))]),
            result("a", &png(8, 8)),
        ];
        let off = prepare_messages(&messages, &ImagePolicy::new(false, None));
        assert!(!off[0].text_content().contains("file"));
        assert!(off[2]
            .text_content()
            .ends_with("bytes, file shots/one .png)]"));
        assert!(off[3].text_content().contains(", file two.png)"));
        assert!(off[5].text_content().contains(", file three.png)"));
        let on = prepare_messages(&messages, &ImagePolicy::new(true, None));
        let broken = on[3].text_content();
        assert!(broken.contains("image could not be decoded"), "{broken}");
        assert!(broken.ends_with("(file two.png)]"), "{broken}");
    }

    #[test]
    fn remembered_images_are_bounded_in_bytes_and_go_when_unused() {
        let converted = |size: usize| Prepared::Converted("image/png", "a".repeat(size).into());
        let held = |cache: &PreparedCache| {
            let mut keys: Vec<u64> = cache.entries.keys().copied().collect();
            keys.sort();
            keys
        };
        let start = Instant::now();
        let mut cache = PreparedCache::default();
        let half = PREPARED_CACHE_BYTES / 2;
        cache.insert(1, converted(half), start);
        cache.insert(2, converted(half), start);
        assert!(cache.get(1, start).is_some());
        // no room for a third: the one unused longest goes
        cache.insert(3, converted(1), start);
        assert_eq!(held(&cache), [1, 3]);
        assert_eq!(cache.bytes, half + 1);
        // one that does not fit at all is not remembered and puts nothing out
        cache.insert(4, converted(PREPARED_CACHE_BYTES + 1), start);
        assert_eq!(held(&cache), [1, 3]);
        let later = start + PREPARED_CACHE_IDLE / 2;
        assert!(cache.get(3, later).is_some());
        assert!(cache.get(1, start + PREPARED_CACHE_IDLE).is_none());
        assert_eq!(held(&cache), [3]);
        assert_eq!(cache.bytes, 1);
    }

    #[test]
    fn an_image_already_prepared_is_not_decoded_again() {
        let policy = ImagePolicy::new(true, None);
        // a size no other test uses, so the count is this test's own
        let data = png(13, 7);
        let decodes = || DECODES.with(std::cell::Cell::get);
        let start = decodes();
        for _ in 0..5 {
            let (mime, out) = prepare_image("image/png", &data, &policy).unwrap();
            assert_eq!((mime.as_str(), out.as_str()), ("image/png", data.as_str()));
        }
        assert_eq!(decodes(), start + 1);
        // another policy is another entry; a converted image comes back converted each time
        let converting = ImagePolicy {
            accepted_formats: &["jpeg"],
            ..policy
        };
        let first = prepare_image("image/png", &data, &converting).unwrap();
        let second = prepare_image("image/png", &data, &converting).unwrap();
        assert_eq!(first.0, "image/jpeg");
        assert_eq!(first, second);
        assert_eq!(decodes(), start + 2);
        // an error is remembered too
        let bad = base64::engine::general_purpose::STANDARD.encode(b"not an image, 13x7");
        assert!(prepare_image("image/png", &bad, &policy).is_err());
        assert!(prepare_image("image/png", &bad, &policy).is_err());
        assert_eq!(decodes(), start + 3);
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
