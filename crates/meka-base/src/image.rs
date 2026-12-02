//! Image format handling: detects the format of fetched/loaded bytes and, when needed, transcodes
//! uncommon formats (TIFF, ICO, HDR, EXR, TGA, PNM, QOI, DDS, Farbfeld) into PNG so providers can
//! accept them as multimodal input. Also encodes payloads to base64 for the API.

use std::io::Cursor;

use base64::Engine;
use image::ImageFormat;
use serde::{Deserialize, Serialize};

/// Maximum raw image bytes before base64 encoding. Keeps the resulting base64 payload under ~5
/// MB, a safe ceiling across providers.
pub const MAX_IMAGE_RAW_BYTES: usize = 3_750_000;

/// Formats a multimodal provider (Claude, OpenAI) accepts directly in an `Image` content block:
/// the four both document. Anything else must be converted to PNG.
const NATIVE_FORMATS: &[ImageFormat] = &[
    ImageFormat::Png,
    ImageFormat::Jpeg,
    ImageFormat::Gif,
    ImageFormat::WebP,
];

/// The JPEG qualities a downscaled image is tried at, best first, until one fits
/// [`MAX_IMAGE_RAW_BYTES`].
const JPEG_QUALITIES: [u8; 4] = [85, 70, 55, 40];

/// Classification of an input image for downstream handling.
#[derive(Debug, PartialEq, Eq)]
pub enum ImageHandling {
    /// Format is already provider-native; pass bytes through unchanged.
    PassThrough(ImageFormat),
    /// Format is decodable by the `image` crate; convert to PNG.
    Convert(ImageFormat),
    /// Unknown format, or the decoder isn't compiled into this build.
    Unsupported,
}

fn classify_format(format: ImageFormat) -> ImageHandling {
    if !format.reading_enabled() {
        return ImageHandling::Unsupported;
    }
    if NATIVE_FORMATS.contains(&format) {
        ImageHandling::PassThrough(format)
    } else {
        ImageHandling::Convert(format)
    }
}

/// Classify an HTTP `Content-Type` value. Strips `; charset=...` parameters, normalizes common
/// aliases that the `image` crate doesn't recognize, then delegates to
/// `ImageFormat::from_mime_type`.
pub fn classify_content_type(content_type: &str) -> ImageHandling {
    let Some(primary) = content_type.split(';').next() else {
        return ImageHandling::Unsupported;
    };
    let primary = primary.trim().to_ascii_lowercase();

    // `image::ImageFormat::from_mime_type` only accepts canonical forms, so fold a handful of
    // widely-used aliases into their canonical equivalents.
    let canonical = match primary.as_str() {
        "image/jpg" => "image/jpeg",
        "image/x-ms-bmp" => "image/bmp",
        "image/x-tiff" => "image/tiff",
        other => other,
    };

    match ImageFormat::from_mime_type(canonical) {
        Some(format) => classify_format(format),
        None => ImageHandling::Unsupported,
    }
}

/// Whether `media_type` names a raster image format this build decodes: what a stored blob may be
/// labeled, since the label is served back as a `Content-Type`.
pub fn is_raster_media_type(media_type: &str) -> bool {
    classify_content_type(media_type) != ImageHandling::Unsupported
}

/// Classify a file extension (lowercase, no leading dot).
pub fn classify_extension(extension: &str) -> ImageHandling {
    match ImageFormat::from_extension(extension) {
        Some(format) => classify_format(format),
        None => ImageHandling::Unsupported,
    }
}

/// Classify an image by sniffing its magic bytes via `image::guess_format`.
pub fn classify_bytes(bytes: &[u8]) -> ImageHandling {
    match image::guess_format(bytes) {
        Ok(format) => classify_format(format),
        Err(_) => ImageHandling::Unsupported,
    }
}

/// The most memory one image decode may allocate.
///
/// A payload Meka accepts is capped at a few megabytes, but compression ratio is not bounded: a
/// small PNG can describe a 60000x60000 canvas and decode to gigabytes. `image` allocates
/// optimistically unless told otherwise, so this is the only thing standing between a crafted image
/// in a tool result and the process. 128 MiB is a 5792x5792 RGBA image, far past any real
/// screenshot or diagram.
const MAX_DECODE_ALLOC_BYTES: usize = 128 * crate::text::MIB;

/// Decode image bytes under [`MAX_DECODE_ALLOC_BYTES`]; see [`decode_under_ceiling`].
///
/// The ceiling gets its own message. Hitting it says the image is *large*, not damaged, and the
/// conversion path has no choice but to fail either way, but telling somebody their file failed
/// to decode when it is merely a 6400x6400 TIFF sends them to re-export a file that was never
/// broken. The pass-through path treats the same condition as a pass (see
/// [`refuse_if_undecodable`]), so the two only diverge on what they can *do*, never on what they
/// claim.
fn decode_with_limits(bytes: &[u8], format: ImageFormat) -> Result<Decoded, String> {
    decode_under_ceiling(bytes, format, MAX_DECODE_ALLOC_BYTES).map_err(|error| match error {
        image::ImageError::Limits(_) => format!(
            "{:?} image is too large to convert: decoding it would need more than {}; downscale \
             it first",
            format,
            crate::text::format_size(MAX_DECODE_ALLOC_BYTES)
        ),
        error => format!("failed to decode {format:?} image: {error}"),
    })
}

/// What a screen can draw of `bytes`: the pixel size its header states, and its pixels decoded
/// under the ceiling every decode keeps to, each `None` when it does not read.
pub fn decode_for_display(bytes: &[u8]) -> (Option<(u32, u32)>, Option<Decoded>) {
    let Ok(format) = image::guess_format(bytes) else {
        return (None, None);
    };
    let size = read_image_dimensions(bytes, format).ok();
    let pixels = match decode_with_limits(bytes, format) {
        Ok(pixels) => Some(pixels),
        Err(error) => {
            tracing::debug!("failed to decode an image to draw: {error}");
            None
        }
    };
    (size, pixels)
}

/// An image's pixels as decoded, with the turn that sets them the way up the image records it was
/// taken still to make: a phone's photo states its orientation rather than storing its pixels
/// upright, and every reader of the pixels wants them upright, a copy re-encoded for a provider,
/// which keeps no orientation of its own, as much as the screen. The only ways out make the turn,
/// so no reader can take them sideways.
pub struct Decoded {
    pixels: image::DynamicImage,
    orientation: image::metadata::Orientation,
}

impl Decoded {
    /// The pixels upright at their full size, which a quarter turn copies whole beside the decode.
    pub(crate) fn upright(self) -> image::DynamicImage {
        let mut pixels = self.pixels;
        pixels.apply_orientation(self.orientation);
        pixels
    }

    /// The pixels made to fit `width` by `height` as they stand upright, by `shrink`, then turned
    /// upright, so a quarter turn copies the small image rather than the decode. `shrink` is handed
    /// the pixels as stored and the bounds as they lie on them, swapped for a quarter turn.
    pub fn upright_within(
        self,
        width: u32,
        height: u32,
        shrink: impl FnOnce(image::DynamicImage, u32, u32) -> image::DynamicImage,
    ) -> image::DynamicImage {
        use image::metadata::Orientation;
        let quarter = matches!(
            self.orientation,
            Orientation::Rotate90
                | Orientation::Rotate270
                | Orientation::Rotate90FlipH
                | Orientation::Rotate270FlipH
        );
        let (width, height) = if quarter {
            (height, width)
        } else {
            (width, height)
        };
        let mut pixels = shrink(self.pixels, width, height);
        pixels.apply_orientation(self.orientation);
        pixels
    }
}

/// The pixels of `bytes` within `ceiling` bytes, with the orientation the image records, which
/// [`Decoded`] applies. The buffer the pixels decode into counts against the ceiling as
/// `ImageReader::decode` counts it, and the decoder works within what is left. An orientation that
/// does not read leaves the pixels as stored, as an image that states none is: it is metadata, and
/// the pixels it would turn decoded.
fn decode_under_ceiling(
    bytes: &[u8],
    format: ImageFormat,
    ceiling: usize,
) -> image::ImageResult<Decoded> {
    use image::{ImageDecoder as _, metadata::Orientation};
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(ceiling as u64);
    let mut reader = image::ImageReader::with_format(Cursor::new(bytes), format);
    reader.limits(limits.clone());
    let mut decoder = reader.into_decoder()?;
    let orientation = decoder.orientation().unwrap_or_else(|error| {
        tracing::debug!("failed to read an image's orientation: {error}");
        Orientation::NoTransforms
    });
    limits.reserve(decoder.total_bytes())?;
    decoder.set_limits(limits)?;
    Ok(Decoded {
        pixels: image::DynamicImage::from_decoder(decoder)?,
        orientation,
    })
}

/// Whether `bytes` really are a `format` image, for the pass-through path that forwards them
/// unaltered.
///
/// `Err` means the payload is broken and must not be sent. `Ok` means one of two things, and they
/// are deliberately the same answer: it decoded, or decoding it would have cost more than
/// [`MAX_DECODE_ALLOC_BYTES`] and Meka declined to find out.
///
/// Treating the limit as a pass is not a hole in the check. That ceiling exists to stop a crafted
/// image exhausting *Meka's* memory, and refusing to decode achieves that whether or not the bytes
/// are then forwarded; the provider does its own decoding either way. Refusing outright would
/// instead reject legitimate images, because the ceiling is a pixel count rather than a file size:
/// a 6000x6000 screenshot compresses to a few hundred kilobytes and is well inside every provider's
/// dimension cap, but decodes to 137 MB. The failures this function exists to catch (truncation,
/// a corrupt header, a wrong CRC) all arrive as [`image::ImageError::Decoding`] and are refused.
fn refuse_if_undecodable(bytes: &[u8], format: ImageFormat) -> Result<(), String> {
    if format == ImageFormat::Jpeg {
        return refuse_undecodable_jpeg(bytes);
    }
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(MAX_DECODE_ALLOC_BYTES as u64);
    let mut reader = image::ImageReader::with_format(Cursor::new(bytes), format);
    reader.limits(limits);
    match reader.decode() {
        Ok(_) => Ok(()),
        // Checked against the declared dimensions before any buffer is reserved, so this costs
        // nothing beyond parsing the header.
        Err(image::ImageError::Limits(_)) => Ok(()),
        Err(error) => Err(format!("failed to decode {format:?} image: {error}")),
    }
}

/// The JPEG half of [`refuse_if_undecodable`], which cannot go through `image` at all.
///
/// `image`'s JPEG codec constructs `zune_core::options::DecoderOptions` with
/// `set_strict_mode(false)` at every site and exposes no way to change it, so `ImageReader::decode`
/// answers `Ok` for a JPEG truncated to a *tenth* of its bytes: the decoder fills the missing scan
/// with what it has and returns a picture. A guard that passes that is not a guard, and JPEG is the
/// format most likely to arrive truncated, so Meka drives the same decoder itself with strict mode
/// on. Measured: strict refuses truncation at every fraction from 10% to 99% and refuses a
/// corrupted scan, while accepting baseline, progressive, optimized, 4:4:4 and grayscale JPEGs
/// unchanged.
///
/// The obvious alternative, checking for a trailing `FF D9` end-of-image marker, is worse in both
/// directions: it misses corruption that leaves the marker intact, and it refuses the valid files
/// that carry bytes after it.
///
/// The header is read first so this can honor [`MAX_DECODE_ALLOC_BYTES`] the way every other
/// format does, and the decoder's defaults get two things wrong:
///
/// `DecoderOptions::default()` caps each axis at 16384 and enforces that in frame-header parsing,
/// independently of strict mode. A 1080x20000 full-page mobile screenshot is a few hundred
/// kilobytes, sniffs clean, decodes fine under `image`, and would be refused here as "failed to
/// decode" with a message telling the *user* to call `set_limits`. Raising the axis caps to JPEG's
/// own format maximum removes a refusal that is never about the image being broken.
///
/// Those same caps then permit 16384x16384x3, about 805 MB, against a ceiling of 128 MiB.
/// `output_buffer_size` is computed from the frame header and allocated in one go, so it is the
/// exact analog of a PNG's `IHDR` and is checked the same way: over the ceiling means Meka
/// declines to find out, which is a pass, not a refusal (see [`refuse_if_undecodable`]).
fn refuse_undecodable_jpeg(bytes: &[u8]) -> Result<(), String> {
    let options = zune_core::options::DecoderOptions::default()
        .set_strict_mode(true)
        .set_max_width(usize::from(u16::MAX))
        .set_max_height(usize::from(u16::MAX));
    let mut decoder = zune_jpeg::JpegDecoder::new_with_options(Cursor::new(bytes), options);
    decoder
        .decode_headers()
        .map_err(|error| format!("failed to decode Jpeg image: {error}"))?;
    // Unknown rather than large: nothing to weigh against the ceiling, so fall through and let the
    // decode speak.
    //
    // A size that cannot be computed is treated as over the ceiling rather than fallen through,
    // which is the fail-safe direction and also removes a panic: `output_buffer_size` returns
    // `None` on overflow, and `decode` opens by unwrapping it. Unreachable on a 64-bit target,
    // reachable on a 32-bit one now that the axis caps are raised.
    //
    // Strictly greater, matching `image::Limits`, which permits an allocation *equal* to
    // `max_alloc` and fails only past it. The two paths have to agree at the boundary or the same
    // 128 MiB image is judged by one and waved through by the other depending on its format. A
    // mutation to `>=` survives the suite: killing it needs a JPEG whose decoded size is exactly
    // the ceiling, which is constructible (grayscale 16384x8192) but costs 128 MiB in the test to
    // assert a difference that is definitionally the wrong way round.
    let within_ceiling = decoder
        .output_buffer_size()
        .and_then(|size| u64::try_from(size).ok())
        .is_some_and(|size| size <= MAX_DECODE_ALLOC_BYTES as u64);
    if !within_ceiling {
        return Ok(());
    }
    decoder
        .decode()
        .map(|_| ())
        .map_err(|error| format!("failed to decode Jpeg image: {error}"))
}

/// Decode arbitrary supported image bytes and re-encode as PNG.
pub(crate) fn convert_to_png(bytes: &[u8], source: ImageFormat) -> Result<Vec<u8>, String> {
    let decoded = decode_with_limits(bytes, source)?.upright();

    let mut out = Vec::new();
    decoded
        .write_to(&mut Cursor::new(&mut out), ImageFormat::Png)
        .map_err(|error| format!("failed to re-encode image as PNG: {error}"))?;
    Ok(out)
}

/// Read just the image dimensions without materializing pixel data. Cheap for native formats that
/// carry W×H in the header (PNG/JPEG/GIF/WebP/BMP). Used by the Claude provider's per-request
/// downscale path.
pub fn read_image_dimensions(bytes: &[u8], format: ImageFormat) -> Result<(u32, u32), String> {
    let reader = image::ImageReader::with_format(Cursor::new(bytes), format);
    reader
        .into_dimensions()
        .map_err(|error| format!("failed to read {format:?} image dimensions: {error}"))
}

/// Decode `bytes`, downscale (preserving aspect ratio) if either dimension exceeds `max_dim`, and
/// re-encode within [`MAX_IMAGE_RAW_BYTES`], returning `(media_type, bytes)`. Provider-agnostic
/// plumbing (called by the Claude provider, where Anthropic enforces a 2000 px cap on multi-image
/// requests). Other providers shouldn't need this.
///
/// A photograph (a JPEG or WebP source) comes back as JPEG: as PNG, a 2000 px photo is several
/// megabytes past the per-image ceiling, which the provider rejects. Anything else comes back as
/// PNG, whose screenshots and diagrams compress well, and as JPEG only when the PNG does not fit.
pub fn downscale_to_dim_cap(
    bytes: &[u8],
    source: ImageFormat,
    max_dim: u32,
) -> Result<(&'static str, Vec<u8>), String> {
    // Ask the header first. An image already inside the cap needs no work at all, and decoding it
    // only to re-encode the same pixels is the common case: every request would re-decode every
    // attached image, most of which are never oversized.
    if let Ok((width, height)) = read_image_dimensions(bytes, source)
        && width <= max_dim
        && height <= max_dim
        && source == ImageFormat::Png
    {
        return Ok(("image/png", bytes.to_vec()));
    }

    let scaled = decode_with_limits(bytes, source)?.upright_within(
        max_dim,
        max_dim,
        |decoded, width, height| {
            if decoded.width() > width || decoded.height() > height {
                decoded.resize(width, height, image::imageops::FilterType::Lanczos3)
            } else {
                decoded
            }
        },
    );
    if !matches!(source, ImageFormat::Jpeg | ImageFormat::WebP) {
        let mut png = Vec::new();
        scaled
            .write_to(&mut Cursor::new(&mut png), ImageFormat::Png)
            .map_err(|error| format!("failed to re-encode image as PNG: {error}"))?;
        if png.len() <= MAX_IMAGE_RAW_BYTES {
            return Ok(("image/png", png));
        }
    }
    let pixels = scaled.to_rgb8();
    for quality in JPEG_QUALITIES {
        let mut jpeg = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, quality)
            .encode_image(&pixels)
            .map_err(|error| format!("failed to re-encode image as JPEG: {error}"))?;
        if jpeg.len() <= MAX_IMAGE_RAW_BYTES {
            return Ok(("image/jpeg", jpeg));
        }
    }
    Err(format!(
        "a {}x{} image does not fit {} even as a JPEG",
        scaled.width(),
        scaled.height(),
        crate::text::format_size(MAX_IMAGE_RAW_BYTES)
    ))
}

/// Run the classification pipeline end-to-end: reject what does not decode, pass through native
/// formats, convert the rest to PNG, enforce the byte cap. Provider-agnostic, so it enforces no
/// per-axis pixel limit: Anthropic's 2000 px multi-image cap is enforced in
/// `crates/meka-provider/src/anthropic/shared.rs`, where the OpenAI backends do not pay for it.
/// Returns `(media_type, bytes)`.
///
/// `hint` is what the *source* claimed the format was (a filename extension, an HTTP
/// `Content-Type`, an MCP server's `mime_type`, a client's declared MIME). It is only consulted
/// when the bytes can't be identified, because every one of those labels is guessable-wrong and the
/// providers sniff: Anthropic rejects a JPEG labeled `image/png` with a 400, and that rejection
/// lands in a `tool_result` already committed to the session, where it fails every subsequent
/// request. Deciding the media type from the bytes is what keeps a mislabel from becoming
/// unrecoverable history.
///
/// The decode check answers that same question one step further in. A correctly labeled image
/// whose payload is truncated or corrupt is refused for the same reason a mislabeled one is: it
/// lands in a committed `tool_result` and fails every later request. Worse, the refusal need not
/// arrive as a 400: a gateway that reports its decoder's exception as a 500 reads to
/// [`crate::error::provider_http_error`] as transient, so the request is retried unchanged rather
/// than repaired, and the session ends the turn unusable.
pub fn prepare_image_payload(
    hint: ImageHandling,
    bytes: &[u8],
) -> Result<(&'static str, Vec<u8>), String> {
    let handling = match classify_bytes(bytes) {
        ImageHandling::Unsupported => hint,
        sniffed => sniffed,
    };

    match handling {
        ImageHandling::PassThrough(format) => {
            if bytes.len() > MAX_IMAGE_RAW_BYTES {
                return Err(format!(
                    "image is too large ({} bytes, max {} bytes / ~5MB base64)",
                    bytes.len(),
                    MAX_IMAGE_RAW_BYTES,
                ));
            }
            // Decoded and thrown away, purely to learn whether it decodes at all. A signature is
            // not a decode: `guess_format` reads eight bytes, so a PNG truncated mid-IDAT and a PNG
            // whose IHDR is zeroed both classify as clean pass-throughs and would travel to the
            // provider as `image/png`, while `Convert` decodes anyway and catches a broken TIFF:
            // safety by accident of which formats need transcoding.
            refuse_if_undecodable(bytes, format)?;
            Ok((format.to_mime_type(), bytes.to_vec()))
        }
        ImageHandling::Convert(format) => {
            let png = convert_to_png(bytes, format)?;
            if png.len() > MAX_IMAGE_RAW_BYTES {
                return Err(format!(
                    "converted image is too large ({} bytes, max {} bytes / ~5MB base64)",
                    png.len(),
                    MAX_IMAGE_RAW_BYTES,
                ));
            }
            Ok((ImageFormat::Png.to_mime_type(), png))
        }
        ImageHandling::Unsupported => Err("unsupported image format".to_string()),
    }
}

/// Normalize raw image bytes into a base64 [`ImageSource`] (byte cap + format conversion via
/// [`prepare_image_payload`]). Used for *input* images (e.g. an ACP client's @-mention or pasted
/// screenshot), parallel to `meka_tools::util::build_image_tool_output` for tool results.
pub fn prepare_image_source(hint: ImageHandling, bytes: &[u8]) -> Result<ImageSource, String> {
    let (media_type, payload) = prepare_image_payload(hint, bytes)?;
    let encoded = base64::engine::general_purpose::STANDARD.encode(&payload);
    Ok(ImageSource::Base64 {
        media_type: media_type.to_string(),
        data: encoded,
    })
}

/// Decode a base64 image supplied by a *client* or an MCP server into an [`ImageSource`]:
/// base64-decode the payload, classify it, then enforce the size cap and convert unsupported
/// formats to PNG. Returns a human-readable message on failure, suitable for surfacing back to the
/// caller as a validation error.
///
/// `declared_mime` is only a hint; [`prepare_image_source`] decides from the bytes. That matters
/// here more than anywhere else, since a declared type from outside is attacker-or-typo controlled.
///
/// Shared by the ACP `session/prompt` handler, the HTTP `POST /turns` handler and an MCP tool's
/// image result, so each enforces identical limits on the images it is handed.
pub fn decode_base64_image(data: &str, declared_mime: &str) -> Result<ImageSource, String> {
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(data.as_bytes())
        .map_err(|error| format!("base64 decode failed: {error}"))?;
    prepare_image_source(classify_content_type(declared_mime), &bytes)
}

/// Number of leading base64 characters that decode to enough bytes for [`image::guess_format`] to
/// identify every format it recognizes: 32 chars decode to 24, and the longest signature it matches
/// is WebP's 12-byte `RIFF....WEBP`. Used where only a base64 string is on hand and decoding a
/// multi-megabyte payload purely to sniff it would be wasteful.
const SNIFF_PREFIX_CHARS: usize = 32;

/// Classify a base64 payload by its magic bytes without decoding all of it.
///
/// Base64 decodes in independent 4-character groups, so a prefix truncated to a multiple of 4
/// decodes on its own. Returns [`ImageHandling::Unsupported`] when the prefix isn't valid base64 or
/// the bytes match no known format, which callers treat the same way as any other unusable image.
pub(crate) fn classify_base64_prefix(data: &str) -> ImageHandling {
    // Bytes rather than chars: a stray multi-byte character would make a char-count prefix unsafe
    // to slice, and any non-alphabet byte fails the decode below anyway.
    let prefix: Vec<u8> = data
        .bytes()
        .filter(|byte| !byte.is_ascii_whitespace())
        .take(SNIFF_PREFIX_CHARS)
        .collect();
    let aligned = prefix
        .get(..prefix.len() - prefix.len() % 4)
        .unwrap_or_default();
    match base64::engine::general_purpose::STANDARD.decode(aligned) {
        Ok(bytes) => classify_bytes(&bytes),
        Err(_) => ImageHandling::Unsupported,
    }
}

/// Where an image's bytes are.
///
/// `Base64` is how an image travels on every wire and how it enters Meka; `Blob` is how it rests in
/// the store and travels in an export, a reference into the `blobs` table by content hash. A
/// conversation is hydrated with every reference resolved back to `Base64`, so everything that
/// builds a request sees bytes, and the store turns bytes back into references as it writes.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ImageSource {
    Base64 {
        media_type: String,
        data: String,
    },
    Blob {
        hash: String,
        media_type: String,
        size: u64,
    },
}

impl ImageSource {
    /// The MIME type the image is declared as, wherever its bytes are.
    pub fn media_type(&self) -> &str {
        match self {
            Self::Base64 { media_type, .. } | Self::Blob { media_type, .. } => media_type,
        }
    }

    /// The base64 payload, when the bytes are here rather than in the store.
    pub fn base64_data(&self) -> Option<&str> {
        match self {
            Self::Base64 { data, .. } => Some(data),
            Self::Blob { .. } => None,
        }
    }
}

/// One image a request budget removed, addressed from the tail of the conversation as the request
/// saw it: `from_end` is how many messages back it sits (1 is the last), `block` the index in that
/// message's content, and `item` the index inside a tool result's content when the image is one,
/// or `None` for an input image block. Lives here rather than beside the event that carries it
/// because the statistics module reports it too, and the two are siblings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RedactedImage {
    pub from_end: usize,
    pub block: usize,
    /// Written `null` for an input image block, and required on read: the migration module gives
    /// one to every redaction that names none.
    #[serde(deserialize_with = "Option::deserialize")]
    pub item: Option<usize>,
}

/// What a provider is sent in place of an image whose bytes were not loaded: a reference that was
/// never resolved is a bug in the hydration path, and a sentence beats a request the provider
/// rejects for a shape it does not know.
pub const UNRESOLVED_IMAGE_PLACEHOLDER: &str =
    "[image unavailable: its bytes were not loaded from the store]";
/// Helpers the image tests share with the tool output's.
#[cfg(any(test, feature = "testing"))]
pub mod testing {
    use image::RgbaImage;

    use super::*;

    #[allow(
        clippy::expect_used,
        reason = "a test fixture panics on failure by design"
    )]
    pub fn synthesize_image_bytes(format: ImageFormat) -> Vec<u8> {
        let img = RgbaImage::from_pixel(4, 4, image::Rgba([128, 64, 200, 255]));
        let mut out = Vec::new();
        img.write_to(&mut Cursor::new(&mut out), format)
            .expect("encode");
        out
    }
}

#[cfg(test)]
mod tests;
