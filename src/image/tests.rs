use image::RgbaImage;

use super::*;
use crate::{conversation::ToolResultContent, tools::util::build_image_tool_output};

fn synthesize_image_bytes(format: ImageFormat) -> Vec<u8> {
    let img = RgbaImage::from_pixel(4, 4, image::Rgba([128, 64, 200, 255]));
    let mut out = Vec::new();
    img.write_to(&mut Cursor::new(&mut out), format)
        .expect("encode");
    out
}

fn synthesize_image_bytes_sized(format: ImageFormat, width: u32, height: u32) -> Vec<u8> {
    let img = RgbaImage::from_pixel(width, height, image::Rgba([128, 64, 200, 255]));
    let mut out = Vec::new();
    img.write_to(&mut Cursor::new(&mut out), format)
        .expect("encode");
    out
}

/// JPEG has no alpha channel, so it needs an RGB source rather than the RGBA one above.
fn synthesize_jpeg_bytes() -> Vec<u8> {
    let img = image::RgbImage::from_pixel(4, 4, image::Rgb([128, 64, 200]));
    let mut out = Vec::new();
    img.write_to(&mut Cursor::new(&mut out), ImageFormat::Jpeg)
        .expect("encode");
    out
}

/// A large JPEG that is cheap to build and cheap to encode: broad flat blocks, so the file
/// stays well inside the byte cap at dimensions whose *decoded* size is the point.
fn synthesize_flat_jpeg(width: u32, height: u32) -> Vec<u8> {
    // A single fill rather than a per-pixel pattern: these two assertions are about declared
    // dimensions, not content, and at ~45 megapixels the pattern was the dominant cost of the
    // whole `image::` test module.
    let img = image::RgbImage::from_pixel(width, height, image::Rgb([96, 128, 200]));
    let mut out = Vec::new();
    img.write_to(&mut Cursor::new(&mut out), ImageFormat::Jpeg)
        .expect("encode");
    out
}

/// A JPEG with enough detail to have a scan worth truncating. A flat fill compresses to a few
/// hundred bytes that are almost all header, so cutting it tests the marker parser rather than
/// the entropy-coded data every real photograph is mostly made of.
fn synthesize_detailed_jpeg(width: u32, height: u32) -> Vec<u8> {
    let mut img = image::RgbImage::new(width, height);
    for (x, y, pixel) in img.enumerate_pixels_mut() {
        *pixel = image::Rgb([
            (x.wrapping_mul(7) ^ y.wrapping_mul(13)) as u8,
            (x.wrapping_mul(31) ^ y.wrapping_mul(3)) as u8,
            (x ^ y) as u8,
        ]);
    }
    let mut out = Vec::new();
    img.write_to(&mut Cursor::new(&mut out), ImageFormat::Jpeg)
        .expect("encode");
    out
}

#[test]
fn classify_content_type_pass_through_png() {
    assert_eq!(
        classify_content_type("image/png"),
        ImageHandling::PassThrough(ImageFormat::Png)
    );
}

#[test]
fn classify_content_type_jpg_alias_passes_through_as_jpeg() {
    assert_eq!(
        classify_content_type("image/jpg"),
        ImageHandling::PassThrough(ImageFormat::Jpeg)
    );
}

#[test]
fn classify_content_type_strips_params_and_case() {
    assert_eq!(
        classify_content_type("Image/PNG; charset=utf-8"),
        ImageHandling::PassThrough(ImageFormat::Png)
    );
}

#[test]
fn classify_content_type_bmp_alias_converts() {
    assert_eq!(
        classify_content_type("image/x-ms-bmp"),
        ImageHandling::Convert(ImageFormat::Bmp)
    );
}

#[test]
fn classify_content_type_convertible_tiff() {
    assert_eq!(
        classify_content_type("image/tiff"),
        ImageHandling::Convert(ImageFormat::Tiff)
    );
    assert_eq!(
        classify_content_type("image/x-tiff"),
        ImageHandling::Convert(ImageFormat::Tiff)
    );
}

#[test]
fn classify_content_type_convertible_ico() {
    assert_eq!(
        classify_content_type("image/vnd.microsoft.icon"),
        ImageHandling::Convert(ImageFormat::Ico)
    );
    assert_eq!(
        classify_content_type("image/x-icon"),
        ImageHandling::Convert(ImageFormat::Ico)
    );
}

#[test]
fn classify_content_type_unsupported() {
    assert_eq!(
        classify_content_type("image/svg+xml"),
        ImageHandling::Unsupported
    );
    assert_eq!(
        classify_content_type("image/jxl"),
        ImageHandling::Unsupported
    );
    assert_eq!(
        classify_content_type("text/html"),
        ImageHandling::Unsupported
    );
    assert_eq!(classify_content_type(""), ImageHandling::Unsupported);
}

#[test]
fn classify_content_type_disabled_decoder() {
    // AVIF decoder is not enabled in our Cargo features, so even though the image crate knows
    // the MIME type, we should report it as Unsupported rather than trying to decode.
    assert_eq!(
        classify_content_type("image/avif"),
        ImageHandling::Unsupported
    );
}

#[test]
fn classify_extension_native() {
    assert_eq!(
        classify_extension("png"),
        ImageHandling::PassThrough(ImageFormat::Png)
    );
    assert_eq!(
        classify_extension("jpg"),
        ImageHandling::PassThrough(ImageFormat::Jpeg)
    );
    assert_eq!(
        classify_extension("jpeg"),
        ImageHandling::PassThrough(ImageFormat::Jpeg)
    );
    assert_eq!(
        classify_extension("bmp"),
        ImageHandling::Convert(ImageFormat::Bmp)
    );
}

#[test]
fn classify_extension_convertible() {
    assert_eq!(
        classify_extension("tiff"),
        ImageHandling::Convert(ImageFormat::Tiff)
    );
    assert_eq!(
        classify_extension("tif"),
        ImageHandling::Convert(ImageFormat::Tiff)
    );
    assert_eq!(
        classify_extension("ico"),
        ImageHandling::Convert(ImageFormat::Ico)
    );
    assert_eq!(
        classify_extension("tga"),
        ImageHandling::Convert(ImageFormat::Tga)
    );
}

#[test]
fn classify_extension_unsupported() {
    assert_eq!(classify_extension("pdf"), ImageHandling::Unsupported);
    assert_eq!(classify_extension("jxl"), ImageHandling::Unsupported);
    assert_eq!(classify_extension("svg"), ImageHandling::Unsupported);
    assert_eq!(classify_extension(""), ImageHandling::Unsupported);
}

#[test]
fn convert_bmp_to_png_roundtrip() {
    let bmp = synthesize_image_bytes(ImageFormat::Bmp);
    let png = convert_to_png(&bmp, ImageFormat::Bmp).expect("convert");
    let decoded = image::load_from_memory_with_format(&png, ImageFormat::Png).expect("decode");
    assert_eq!(decoded.width(), 4);
    assert_eq!(decoded.height(), 4);
}

#[test]
fn convert_tiff_to_png_roundtrip() {
    let tiff = synthesize_image_bytes(ImageFormat::Tiff);
    let png = convert_to_png(&tiff, ImageFormat::Tiff).expect("convert");
    let decoded = image::load_from_memory_with_format(&png, ImageFormat::Png).expect("decode");
    assert_eq!(decoded.width(), 4);
    assert_eq!(decoded.height(), 4);
}

#[test]
fn convert_corrupt_bytes_returns_error() {
    let result = convert_to_png(b"not a real image", ImageFormat::Png);
    assert!(result.is_err());
}

#[test]
fn prepare_pass_through_within_limit() {
    let bytes = synthesize_image_bytes(ImageFormat::Png);
    let (media_type, payload) =
        prepare_image_payload(ImageHandling::PassThrough(ImageFormat::Png), &bytes).expect("ok");
    assert_eq!(media_type, "image/png");
    assert_eq!(payload, bytes);
}

/// The defect this decode exists to catch, and the one a signature check cannot.
///
/// `guess_format` reads eight bytes, so a PNG truncated mid-IDAT is still `PassThrough(Png)`
/// and was forwarded verbatim as `image/png`. It then failed in the provider's decoder, inside
/// a `tool_result` already committed to the session, where it failed every later request too.
#[test]
fn prepare_refuses_a_truncated_payload_that_sniffs_clean() {
    let png = synthesize_image_bytes_sized(ImageFormat::Png, 64, 64);
    let truncated = &png[..png.len() / 2];
    assert_eq!(
        classify_bytes(truncated),
        ImageHandling::PassThrough(ImageFormat::Png),
        "the fixture has to still sniff as a clean PNG, or it proves nothing"
    );
    let error = prepare_image_payload(ImageHandling::Unsupported, truncated)
        .expect_err("a payload that does not decode must not be forwarded");
    assert!(error.contains("decode"), "{error}");
}

/// The same defect in JPEG, which `image` cannot answer at all.
///
/// Its JPEG codec hardcodes `set_strict_mode(false)`, so `ImageReader::decode` returns a
/// picture for a stream truncated to a tenth of its bytes. Every fraction is checked because
/// the interesting ones are the *late* truncations: a 99% JPEG is what an interrupted download
/// or a full disk produces, and a header-only check calls it perfect.
#[test]
fn prepare_refuses_a_truncated_jpeg_at_every_depth() {
    let jpeg = synthesize_detailed_jpeg(400, 400);
    for percent in [10usize, 25, 50, 75, 90, 99] {
        let truncated = &jpeg[..jpeg.len() * percent / 100];
        assert_eq!(
            classify_bytes(truncated),
            ImageHandling::PassThrough(ImageFormat::Jpeg),
            "the fixture has to still sniff as a clean JPEG at {percent}%"
        );
        let error = prepare_image_payload(ImageHandling::Unsupported, truncated)
            .expect_err("a truncated JPEG must not be forwarded");
        assert!(error.contains("decode"), "{percent}%: {error}");
    }
}

/// And a scan corrupted in place, which keeps the length and the trailing `FF D9` marker. This
/// is the case that rules out checking for that marker instead of decoding.
#[test]
fn prepare_refuses_a_jpeg_whose_scan_is_corrupt() {
    let mut jpeg = synthesize_detailed_jpeg(400, 400);
    let middle = jpeg.len() / 2;
    for byte in &mut jpeg[middle..middle + 256] {
        *byte ^= 0xFF;
    }
    assert_eq!(
        jpeg[jpeg.len() - 2..],
        [0xFF, 0xD9],
        "the end-of-image marker has to survive, or this proves nothing"
    );
    let error = prepare_image_payload(ImageHandling::Unsupported, &jpeg)
        .expect_err("a corrupt scan must not be forwarded");
    assert!(error.contains("decode"), "{error}");
}

/// A tall JPEG is forwarded, not refused, and does not cost more than the ceiling to find out.
///
/// `zune`'s default axis caps are 16384, enforced in frame-header parsing regardless of strict
/// mode, so a full-page mobile screenshot was refused as "failed to decode" and the user was
/// shown a message telling them to call `set_limits`. It is a few hundred kilobytes, sniffs
/// clean, and decodes fine under the permissive decoder: nothing about it is broken.
///
/// The same defaults would otherwise allow 16384x16384x3 -- about 805 MB against a 128 MiB
/// ceiling -- so this also pins the other direction: an image whose declared frame exceeds the
/// ceiling is passed through *unverified*, exactly as the non-JPEG path treats
/// `ImageError::Limits`, rather than being decoded.
#[test]
fn prepare_forwards_a_jpeg_past_the_axis_and_alloc_ceilings() {
    let tall = synthesize_flat_jpeg(1_080, 20_000);
    assert!(
        tall.len() < MAX_IMAGE_RAW_BYTES,
        "the fixture has to pass the byte cap, or it is refused for the wrong reason"
    );
    assert_eq!(
        classify_bytes(&tall),
        ImageHandling::PassThrough(ImageFormat::Jpeg)
    );
    let (media_type, payload) =
        prepare_image_payload(ImageHandling::Unsupported, &tall).expect("forwarded, not judged");
    assert_eq!(media_type, "image/jpeg");
    assert_eq!(payload, tall, "forwarded unaltered");

    // Over the alloc ceiling (8000 x 6000 x 3 = 144 MB), so Meka must decline to decode it at
    // all. Truncated on purpose: a *valid* oversized JPEG passes whether or not the ceiling is
    // honored, so it cannot tell "declined" from "decoded anyway". This one is refused the
    // moment anything actually decodes it, which makes the pass evidence that nothing did.
    let huge = synthesize_flat_jpeg(8_000, 6_000);
    assert!(
        huge.len() < MAX_IMAGE_RAW_BYTES,
        "still inside the byte cap"
    );
    let truncated = &huge[..huge.len() * 3 / 4];
    assert_eq!(
        classify_bytes(truncated),
        ImageHandling::PassThrough(ImageFormat::Jpeg),
        "the fixture still sniffs as a JPEG"
    );
    prepare_image_payload(ImageHandling::Unsupported, truncated)
        .expect("declining to spend the memory is a pass, not a refusal");
}

/// Strict mode has to stay strict about damage and permissive about everything else. A JPEG
/// carrying bytes after its end-of-image marker is ordinary and must not be refused; so must a
/// tiny one, whose entire scan is shorter than the headers around it.
#[test]
fn prepare_accepts_ordinary_jpegs() {
    let plain = synthesize_jpeg_bytes();
    prepare_image_payload(ImageHandling::PassThrough(ImageFormat::Jpeg), &plain)
        .expect("a 4x4 JPEG is a JPEG");

    let mut trailing = synthesize_detailed_jpeg(64, 64);
    trailing.extend_from_slice(b"trailing bytes some encoders append");
    prepare_image_payload(ImageHandling::PassThrough(ImageFormat::Jpeg), &trailing)
        .expect("bytes after the end-of-image marker are not damage");
}

/// An image too big to decode under the ceiling is forwarded, not refused.
///
/// The check must separate "this is broken" from "I declined to spend the memory finding out".
/// A 6000x6000 screenshot is a few hundred kilobytes, is inside every provider's dimension cap,
/// and decodes to more than [`MAX_DECODE_ALLOC_BYTES`]; refusing it would break a working case
/// to defend Meka's memory, which declining to decode already does.
#[test]
fn prepare_forwards_an_image_too_large_to_decode_under_the_ceiling() {
    let huge = synthesize_image_bytes_sized(ImageFormat::Png, 6000, 6000);
    assert!(
        huge.len() < MAX_IMAGE_RAW_BYTES,
        "the fixture has to pass the byte cap, or it is refused for the wrong reason"
    );
    // Also pins what the *conversion* path says about the same bytes. It has no choice but to
    // fail, and reporting a merely-large image as a corrupt one sends somebody to re-export a
    // file that was never broken.
    let Err(ceiling) = decode_with_limits(&huge, ImageFormat::Png) else {
        panic!("has to exceed the decode ceiling, or it proves nothing");
    };
    assert!(
        ceiling.contains("too large to convert"),
        "a size refusal must not read as a corruption refusal: {ceiling}"
    );
    assert!(
        !ceiling.contains("failed to decode"),
        "and must not carry the corruption wording at all: {ceiling}"
    );
    let (media_type, payload) =
        prepare_image_payload(ImageHandling::Unsupported, &huge).expect("forwarded unverified");
    assert_eq!(media_type, "image/png");
    assert_eq!(payload, huge, "forwarded unaltered");
}

/// The sibling shape: the signature is intact and the header behind it is not, so the failure
/// surfaces from the decoder rather than from a short read.
#[test]
fn prepare_refuses_a_corrupt_header_behind_a_valid_signature() {
    let mut png = synthesize_image_bytes_sized(ImageFormat::Png, 64, 64);
    png[8..16].fill(0);
    assert_eq!(
        classify_bytes(&png),
        ImageHandling::PassThrough(ImageFormat::Png)
    );
    let error = prepare_image_payload(ImageHandling::Unsupported, &png)
        .expect_err("a payload that does not decode must not be forwarded");
    assert!(error.contains("decode"), "{error}");
}

/// Also pins the ordering: the cap is checked before the decode, so an oversized payload is
/// refused for its size rather than paying for a decode it was never going to survive. These
/// bytes are not a PNG, so a decode-first arm would report the wrong reason.
#[test]
fn prepare_pass_through_oversized_errors() {
    let bytes = vec![0u8; MAX_IMAGE_RAW_BYTES + 1];
    let error = prepare_image_payload(ImageHandling::PassThrough(ImageFormat::Png), &bytes)
        .expect_err("should error");
    assert!(error.contains("too large"));
}

#[test]
fn prepare_convert_returns_png() {
    let tiff = synthesize_image_bytes(ImageFormat::Tiff);
    let (media_type, payload) =
        prepare_image_payload(ImageHandling::Convert(ImageFormat::Tiff), &tiff).expect("ok");
    assert_eq!(media_type, "image/png");
    image::load_from_memory_with_format(&payload, ImageFormat::Png).expect("png");
}

#[test]
fn an_unsupported_image_is_refused_as_unsupported() {
    let error =
        prepare_image_payload(ImageHandling::Unsupported, b"anything").expect_err("should err");
    assert!(error.contains("unsupported"));
}

/// The regression this file exists to prevent: a JPEG behind a `.png` name (or a `Content-Type:
/// image/png`) must be labeled `image/jpeg`, because Anthropic sniffs and answers 400.
#[test]
fn prepare_media_type_comes_from_bytes_not_hint() {
    let jpeg = synthesize_jpeg_bytes();
    let (media_type, payload) =
        prepare_image_payload(ImageHandling::PassThrough(ImageFormat::Png), &jpeg).expect("ok");
    assert_eq!(media_type, "image/jpeg");
    assert_eq!(payload, jpeg);
}

/// A hint claiming a native format doesn't skip the transcode when the bytes need one.
#[test]
fn prepare_converts_when_bytes_need_it_despite_native_hint() {
    let tiff = synthesize_image_bytes(ImageFormat::Tiff);
    let (media_type, payload) =
        prepare_image_payload(ImageHandling::PassThrough(ImageFormat::Png), &tiff).expect("ok");
    assert_eq!(media_type, "image/png");
    image::load_from_memory_with_format(&payload, ImageFormat::Png).expect("png");
}

#[test]
fn classify_base64_prefix_identifies_format() {
    let png = base64::engine::general_purpose::STANDARD.encode(synthesize_image_bytes_sized(
        ImageFormat::Png,
        200,
        200,
    ));
    assert!(
        png.len() > SNIFF_PREFIX_CHARS,
        "fixture must be longer than the sniffed prefix"
    );
    assert_eq!(
        classify_base64_prefix(&png),
        ImageHandling::PassThrough(ImageFormat::Png)
    );
}

#[test]
fn classify_base64_prefix_tolerates_whitespace() {
    let raw = base64::engine::general_purpose::STANDARD.encode(synthesize_jpeg_bytes());
    let wrapped = raw
        .as_bytes()
        .chunks(8)
        .map(|chunk| String::from_utf8_lossy(chunk).into_owned())
        .collect::<Vec<_>>()
        .join("\n");
    assert_eq!(
        classify_base64_prefix(&wrapped),
        ImageHandling::PassThrough(ImageFormat::Jpeg)
    );
}

/// Pins [`SNIFF_PREFIX_CHARS`] against whatever `image::guess_format` actually reads, rather
/// than against my reading of its signature table. Sniffing the truncated prefix has to give
/// the same answer as sniffing the whole payload for every format we forward; WebP is the one
/// that matters, since its `RIFF....WEBP` check reaches furthest into the file.
#[test]
fn classify_base64_prefix_matches_full_sniff_for_every_native_format() {
    // Hand-built headers: `image` can't encode all of these, and only the magic bytes are
    // under test.
    let mut webp = b"RIFF".to_vec();
    webp.extend_from_slice(&[0u8; 4]);
    webp.extend_from_slice(b"WEBPVP8 ");
    webp.extend(std::iter::repeat_n(0u8, 64));
    let mut gif = b"GIF89a".to_vec();
    gif.extend(std::iter::repeat_n(0u8, 64));

    let payloads: Vec<(&str, Vec<u8>)> = vec![
        (
            "png",
            synthesize_image_bytes_sized(ImageFormat::Png, 64, 64),
        ),
        ("jpeg", synthesize_jpeg_bytes()),
        ("bmp", synthesize_image_bytes(ImageFormat::Bmp)),
        ("gif", gif),
        ("webp", webp),
    ];

    for (name, bytes) in payloads {
        let full = classify_bytes(&bytes);
        assert_ne!(
            full,
            ImageHandling::Unsupported,
            "{name} fixture must be recognizable at all"
        );
        let encoded = base64::engine::general_purpose::STANDARD.encode(&bytes);
        assert!(
            encoded.len() > SNIFF_PREFIX_CHARS,
            "{name} fixture must exceed the sniffed prefix for this to prove anything"
        );
        assert_eq!(
            classify_base64_prefix(&encoded),
            full,
            "{name}: sniffing the first {SNIFF_PREFIX_CHARS} base64 chars must match sniffing \
                 the whole payload"
        );
    }
}

#[test]
fn classify_base64_prefix_rejects_non_image_and_non_base64() {
    assert_eq!(
        classify_base64_prefix("BASE64DATA"),
        ImageHandling::Unsupported
    );
    assert_eq!(classify_base64_prefix("%%%%"), ImageHandling::Unsupported);
    assert_eq!(classify_base64_prefix(""), ImageHandling::Unsupported);
}

#[test]
fn decode_base64_image_prefers_bytes_over_declared_mime() {
    let data = base64::engine::general_purpose::STANDARD.encode(synthesize_jpeg_bytes());
    let source = decode_base64_image(&data, "image/png").expect("ok");
    assert_eq!(source.media_type(), "image/jpeg");
}

#[test]
fn read_image_dimensions_png() {
    let png = synthesize_image_bytes_sized(ImageFormat::Png, 1234, 567);
    let (width, height) = read_image_dimensions(&png, ImageFormat::Png).expect("ok");
    assert_eq!((width, height), (1234, 567));
}

/// A photo that records it was taken turned comes out of a re-encode upright, since the copy
/// keeps no orientation of its own: a wide image turned a quarter is tall.
#[test]
fn a_re_encoded_photo_is_upright() {
    let jpeg = sideways_photo();
    let (_, out) = downscale_to_dim_cap(&jpeg, ImageFormat::Jpeg, 2000).expect("re-encoded");
    let decoded = image::load_from_memory(&out).expect("decode");
    assert_eq!((decoded.width(), decoded.height()), (40, 80));
    let png = convert_to_png(&jpeg, ImageFormat::Jpeg).expect("converted");
    let decoded = image::load_from_memory(&png).expect("decode");
    assert_eq!((decoded.width(), decoded.height()), (40, 80));
}

/// An 80x40 JPEG whose orientation says it was taken a quarter turn round.
fn sideways_photo() -> Vec<u8> {
    use image::ImageEncoder as _;
    let pixels = image::RgbImage::from_pixel(80, 40, image::Rgb([200, 100, 50]));
    // A big-endian TIFF header and one entry: orientation (0x0112), a short, 6.
    let exif = vec![
        0x4D, 0x4D, 0x00, 0x2A, 0x00, 0x00, 0x00, 0x08, 0x00, 0x01, 0x01, 0x12, 0x00, 0x03, 0x00,
        0x00, 0x00, 0x01, 0x00, 0x06, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    ];
    let mut jpeg = Vec::new();
    let mut encoder = image::codecs::jpeg::JpegEncoder::new(&mut jpeg);
    encoder.set_exif_metadata(exif).expect("exif");
    encoder
        .write_image(pixels.as_raw(), 80, 40, image::ExtendedColorType::Rgb8)
        .expect("encode");
    jpeg
}

/// A photo taken a quarter turn round decodes within a ceiling its pixels fit once: the turn
/// is made on what the reader keeps of them, so it is no reason to refuse a photo the ceiling
/// holds. Shrunk first, the turned copy is the small one, laid the way the bounds ask.
#[test]
fn a_sideways_photo_decodes_within_a_ceiling_that_holds_its_pixels_once() {
    let jpeg = sideways_photo();
    let pixels = 80 * 40 * 3;
    let decoded = decode_under_ceiling(&jpeg, ImageFormat::Jpeg, pixels + pixels / 2)
        .expect("one copy of the pixels fits");
    let shrunk = decoded.upright_within(20, 40, |stored, width, height| {
        assert_eq!(
            (width, height),
            (40, 20),
            "the bounds as they lie on the stored pixels"
        );
        stored.thumbnail_exact(width, height)
    });
    assert_eq!((shrunk.width(), shrunk.height()), (20, 40));
}

#[test]
fn downscale_to_dim_cap_resizes_oversized() {
    let png = synthesize_image_bytes_sized(ImageFormat::Png, 2400, 1200);
    let (media_type, out) = downscale_to_dim_cap(&png, ImageFormat::Png, 2000).expect("ok");
    assert_eq!(media_type, "image/png");
    let decoded = image::load_from_memory_with_format(&out, ImageFormat::Png).expect("decode");
    assert!(decoded.width() <= 2000 && decoded.height() <= 2000);
    // Aspect ratio preserved (2:1).
    assert_eq!(decoded.width() / decoded.height(), 2);
}

#[test]
fn downscale_to_dim_cap_passes_through_dimensions_when_within_cap() {
    // Always re-encodes as PNG, but dimensions match the input when already within cap.
    let png = synthesize_image_bytes_sized(ImageFormat::Png, 800, 400);
    let (_, out) = downscale_to_dim_cap(&png, ImageFormat::Png, 2000).expect("ok");
    let decoded = image::load_from_memory_with_format(&out, ImageFormat::Png).expect("decode");
    assert_eq!((decoded.width(), decoded.height()), (800, 400));
}

#[test]
fn downscale_to_dim_cap_handles_non_native_format() {
    let bmp = synthesize_image_bytes_sized(ImageFormat::Bmp, 2400, 600);
    let (media_type, png) = downscale_to_dim_cap(&bmp, ImageFormat::Bmp, 2000).expect("ok");
    assert_eq!(media_type, "image/png");
    let decoded = image::load_from_memory_with_format(&png, ImageFormat::Png).expect("decode");
    assert!(decoded.width() <= 2000 && decoded.height() <= 2000);
}

/// A photograph downscaled to the cap stays a JPEG inside the per-image ceiling: as a PNG, a
/// photo at 2000 px is several megabytes past it, and the provider rejects an image over it.
#[test]
fn a_downscaled_photo_stays_a_jpeg_inside_the_ceiling() {
    let mut seed: u32 = 0x2545_F491;
    let photo = image::RgbImage::from_fn(1200, 900, |_, _| {
        let mut channel = || {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            (seed & 0xFF) as u8
        };
        image::Rgb([channel(), channel(), channel()])
    });
    let mut jpeg = Vec::new();
    photo
        .write_to(&mut Cursor::new(&mut jpeg), ImageFormat::Jpeg)
        .expect("encode");
    let (media_type, out) = downscale_to_dim_cap(&jpeg, ImageFormat::Jpeg, 1000).expect("ok");
    assert_eq!(media_type, "image/jpeg");
    assert!(out.len() <= MAX_IMAGE_RAW_BYTES, "{} bytes", out.len());
    let decoded = image::load_from_memory_with_format(&out, ImageFormat::Jpeg).expect("decode");
    assert_eq!((decoded.width(), decoded.height()), (1000, 750));
}

#[test]
fn classify_bytes_png() {
    let png = synthesize_image_bytes(ImageFormat::Png);
    assert_eq!(
        classify_bytes(&png),
        ImageHandling::PassThrough(ImageFormat::Png)
    );
}

#[test]
fn classify_bytes_tiff() {
    let tiff = synthesize_image_bytes(ImageFormat::Tiff);
    assert_eq!(
        classify_bytes(&tiff),
        ImageHandling::Convert(ImageFormat::Tiff)
    );
}

#[test]
fn classify_bytes_garbage_is_unsupported() {
    assert_eq!(classify_bytes(b"not an image"), ImageHandling::Unsupported);
    assert_eq!(classify_bytes(&[]), ImageHandling::Unsupported);
}

#[test]
fn build_image_tool_output_pass_through_png() {
    let png = synthesize_image_bytes(ImageFormat::Png);
    let output = build_image_tool_output(
        "Image fetched from https://example.com/a.png",
        ImageHandling::PassThrough(ImageFormat::Png),
        &png,
    );
    assert!(!output.is_error);
    assert_eq!(output.content.len(), 2);
    match &output.content[0] {
        ToolResultContent::ImageCaption { caption } => {
            assert!(caption.contains("https://example.com/a.png"));
        }
        _ => panic!("first block should be the caption"),
    }
    match &output.content[1] {
        ToolResultContent::Image { source } => {
            assert_eq!(source.media_type(), "image/png");
            let decoded = base64::engine::general_purpose::STANDARD
                .decode(source.base64_data().expect("inline bytes"))
                .expect("valid base64");
            assert_eq!(decoded, png);
        }
        _ => panic!("second block should be Image"),
    }
}

#[test]
fn build_image_tool_output_oversized_returns_error() {
    let bytes = vec![0u8; MAX_IMAGE_RAW_BYTES + 1];
    let output = build_image_tool_output(
        "Image fetched from https://example.com/big.png",
        ImageHandling::PassThrough(ImageFormat::Png),
        &bytes,
    );
    assert!(output.is_error);
    let text = match &output.content[0] {
        ToolResultContent::Text { text } => text.clone(),
        _ => panic!("expected Text block"),
    };
    assert!(text.contains("too large"));
    assert!(text.contains("big.png"));
}

#[test]
fn build_image_tool_output_converts_tiff_to_png() {
    let tiff = synthesize_image_bytes(ImageFormat::Tiff);
    let output = build_image_tool_output(
        "rendered image",
        ImageHandling::Convert(ImageFormat::Tiff),
        &tiff,
    );
    assert!(!output.is_error);
    match &output.content[1] {
        ToolResultContent::Image { source } => {
            assert_eq!(source.media_type(), "image/png");
        }
        _ => panic!("expected Image block"),
    }
}
