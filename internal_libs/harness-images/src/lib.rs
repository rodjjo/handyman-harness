//! Image preparation for **vision input**.
//!
//! A user can attach images to a message, and the model is sent them as OpenAI multimodal content
//! parts. Before that happens the bytes go through one policy, here, and only here:
//!
//! * **the bound** — an image is scaled down, aspect ratio preserved, until it holds at most
//!   [`DEFAULT_MAX_PIXELS`] pixels (1080×1080 = 1 166 400 by default). The bound is on the **total
//!   pixel count**, not on a side: a 2000×500 image (1 000 000 pixels) is already inside it and is
//!   left alone, where a per-side bound would have thrown away two thirds of it. An image that
//!   fits is **byte-for-byte untouched** — no re-encode, no quality loss, no work;
//! * **never up** — a small image is never enlarged to reach the bound. Enlarging costs tokens and
//!   adds no information;
//! * **a format the vision stack accepts** — PNG stays PNG (it may carry transparency), everything
//!   else becomes JPEG, which is what keeps a photograph from arriving as a multi-megabyte PNG;
//! * **a byte ceiling** — an upload over [`MAX_UPLOAD_BYTES`] is refused before it is decoded, so a
//!   hostile or accidental huge file cannot balloon the process.
//!
//! The result carries the dimensions it ended up with, so callers (the transcript, the browser, the
//! token meter) do not have to decode the image again to learn them.

use std::io::Cursor;

/// The default bound on the **total number of pixels** an image may have: 1080 × 1080.
///
/// A pixel *count*, not a side length, because that is what the bound is for: the cost of an image
/// to the model grows with how much of it there is, not with how long one of its sides happens to
/// be. Bounding each side instead would waste most of the budget on a panorama (a 4000×300
/// strip would be shrunk to 1080×81 — 87 000 pixels of a 1 166 400 budget) while punishing a square
/// for the same total. Aspect ratio is preserved either way; this one spends the budget.
pub const DEFAULT_MAX_PIXELS: u64 = 1080 * 1080; // 1_166_400

/// The largest upload this crate will decode.
pub const MAX_UPLOAD_BYTES: usize = 25 * 1024 * 1024;

/// JPEG quality used when a resize has to re-encode a non-PNG image. High enough that the model
/// sees what the user saw, low enough that a photograph is not sent as a bitmap.
const JPEG_QUALITY: u8 = 85;

/// A raster container this crate accepts, decided by **magic bytes** (the declared media type is
/// never the authority: a mislabeled file would otherwise be decoded as the wrong thing).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImageFormat {
    /// PNG.
    Png,
    /// JPEG.
    Jpeg,
    /// GIF.
    Gif,
    /// WebP.
    Webp,
}

impl ImageFormat {
    /// The media type for this container.
    pub fn media_type(self) -> &'static str {
        match self {
            ImageFormat::Png => "image/png",
            ImageFormat::Jpeg => "image/jpeg",
            ImageFormat::Gif => "image/gif",
            ImageFormat::Webp => "image/webp",
        }
    }

    /// The file extension (no dot) for this container.
    pub fn extension(self) -> &'static str {
        match self {
            ImageFormat::Png => "png",
            ImageFormat::Jpeg => "jpg",
            ImageFormat::Gif => "gif",
            ImageFormat::Webp => "webp",
        }
    }
}

/// Why an image could not be prepared.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImageError {
    /// The upload is larger than [`MAX_UPLOAD_BYTES`].
    TooLarge {
        /// The size that was offered.
        bytes: usize,
        /// The ceiling.
        limit: usize,
    },
    /// The bytes are not PNG, JPEG, GIF, or WebP.
    Unsupported,
    /// The bytes look like a supported container but could not be decoded.
    Decode(String),
    /// The resized image could not be encoded.
    Encode(String),
}

impl std::fmt::Display for ImageError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ImageError::TooLarge { bytes, limit } => {
                write!(f, "image is too large ({bytes} bytes); the limit is {limit} bytes")
            }
            ImageError::Unsupported => write!(f, "not a supported image (expected PNG, JPEG, GIF, or WebP)"),
            ImageError::Decode(reason) => write!(f, "could not decode the image: {reason}"),
            ImageError::Encode(reason) => write!(f, "could not encode the resized image: {reason}"),
        }
    }
}

impl std::error::Error for ImageError {}

/// An image ready to be attached to a message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedImage {
    /// The bytes to store and send: the original ones when nothing had to change.
    pub bytes: Vec<u8>,
    /// The container of [`PreparedImage::bytes`].
    pub format: ImageFormat,
    /// Width in pixels, after any resize.
    pub width: u32,
    /// Height in pixels, after any resize.
    pub height: u32,
    /// Whether the image was scaled down.
    pub resized: bool,
}

impl PreparedImage {
    /// The media type of the prepared bytes.
    pub fn media_type(&self) -> &'static str {
        self.format.media_type()
    }

    /// The file extension of the prepared bytes (no dot).
    pub fn extension(&self) -> &'static str {
        self.format.extension()
    }
}

/// The container of `bytes`, from its leading magic bytes.
pub fn detect_format(bytes: &[u8]) -> Option<ImageFormat> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some(ImageFormat::Png)
    } else if bytes.starts_with(b"\xFF\xD8\xFF") {
        Some(ImageFormat::Jpeg)
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some(ImageFormat::Gif)
    } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some(ImageFormat::Webp)
    } else {
        None
    }
}

/// Prepare `bytes` for vision input: detect, bound, and re-encode only when the bound was hit.
///
/// See the crate docs for the policy. `max_pixels` is the bound on the image's **total** pixel
/// count (`width × height`).
pub fn prepare(bytes: &[u8], max_pixels: u64) -> Result<PreparedImage, ImageError> {
    prepare_with_limits(bytes, max_pixels, MAX_UPLOAD_BYTES)
}

/// [`prepare`] with an explicit byte ceiling, so the ceiling itself is testable without allocating
/// a [`MAX_UPLOAD_BYTES`]-sized buffer.
pub fn prepare_with_limits(bytes: &[u8], max_pixels: u64, max_bytes: usize) -> Result<PreparedImage, ImageError> {
    if bytes.len() > max_bytes {
        return Err(ImageError::TooLarge { bytes: bytes.len(), limit: max_bytes });
    }
    let source = detect_format(bytes).ok_or(ImageError::Unsupported)?;
    let decoded = image::load_from_memory(bytes).map_err(|err| ImageError::Decode(err.to_string()))?;
    let (width, height) = (decoded.width(), decoded.height());
    let max_pixels = max_pixels.max(1);

    // Already inside the bound: hand back exactly what the user uploaded.
    if width as u64 * height as u64 <= max_pixels {
        return Ok(PreparedImage { bytes: bytes.to_vec(), format: source, width, height, resized: false });
    }

    // Scale by *area*: one factor applied to both sides, so the ratio is preserved exactly and the
    // result holds `max_pixels` pixels. `floor` (rather than a round-and-adjust loop) is what makes
    // the bound a guarantee — `floor(a) ≤ a` and `floor(b) ≤ b`, so the product cannot exceed the
    // real-valued `w·s · h·s = max_pixels`.
    let scale = (max_pixels as f64 / (width as u64 * height as u64) as f64).sqrt();
    let target_width = ((width as f64 * scale).floor() as u32).max(1);
    let target_height = ((height as f64 * scale).floor() as u32).max(1);
    let resized = decoded.resize_exact(target_width, target_height, image::imageops::FilterType::Lanczos3);

    // PNG keeps PNG (a lossless source stays lossless); anything else that actually uses its alpha
    // channel also becomes PNG (JPEG has none), and a plain opaque image becomes JPEG — which is
    // what keeps a photograph from arriving as a multi-megabyte bitmap.
    let (format, encoded) = if source == ImageFormat::Png || has_transparency(&resized) {
        (ImageFormat::Png, encode_png(&resized)?)
    } else {
        (ImageFormat::Jpeg, encode_jpeg(&resized)?)
    };
    Ok(PreparedImage { bytes: encoded, format, width: target_width, height: target_height, resized: true })
}

/// Prepare with the default bound.
pub fn prepare_default(bytes: &[u8]) -> Result<PreparedImage, ImageError> {
    prepare(bytes, DEFAULT_MAX_PIXELS)
}

/// Whether any pixel is not fully opaque. `DynamicImage::color().has_alpha()` only says the buffer
/// *has* an alpha channel (a GIF, a WebP, or an RGBA PNG that is entirely opaque all report one),
/// so the pixels are what decide whether JPEG would silently throw information away.
fn has_transparency(image: &image::DynamicImage) -> bool {
    if !image.color().has_alpha() {
        return false;
    }
    image.to_rgba8().pixels().any(|pixel| pixel.0[3] < 255)
}

/// Encode as PNG.
fn encode_png(image: &image::DynamicImage) -> Result<Vec<u8>, ImageError> {
    let mut out = Vec::new();
    image
        .write_to(&mut Cursor::new(&mut out), image::ImageFormat::Png)
        .map_err(|err| ImageError::Encode(err.to_string()))?;
    Ok(out)
}

/// Encode as JPEG at [`JPEG_QUALITY`].
fn encode_jpeg(image: &image::DynamicImage) -> Result<Vec<u8>, ImageError> {
    let mut out = Vec::new();
    let mut encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, JPEG_QUALITY);
    encoder
        .encode_image(image)
        .map_err(|err| ImageError::Encode(err.to_string()))?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{DynamicImage, ImageFormat as Container, Rgba, RgbaImage};

    /// A PNG of `width`×`height` with an opaque gradient, and — when `transparent` is set — a
    /// fully transparent band across the left third, so transparency has to survive the resize as
    /// a *region* (a lone transparent pixel would be blended away by the resampling filter, which
    /// is correct behaviour, not a bug).
    fn png(width: u32, height: u32, transparent: bool) -> Vec<u8> {
        let mut buffer = RgbaImage::new(width, height);
        let band = if transparent { width / 3 } else { 0 };
        for (x, y, pixel) in buffer.enumerate_pixels_mut() {
            *pixel = if x < band { Rgba([0, 0, 0, 0]) } else { Rgba([(x % 256) as u8, (y % 256) as u8, 128, 255]) };
        }
        let mut out = Vec::new();
        DynamicImage::ImageRgba8(buffer)
            .write_to(&mut Cursor::new(&mut out), Container::Png)
            .expect("encode test png");
        out
    }

    /// A JPEG of `width`×`height`.
    fn jpeg(width: u32, height: u32) -> Vec<u8> {
        let buffer = image::RgbImage::from_fn(width, height, |x, y| image::Rgb([(x % 256) as u8, (y % 256) as u8, 64]));
        let mut out = Vec::new();
        DynamicImage::ImageRgb8(buffer)
            .write_to(&mut Cursor::new(&mut out), Container::Jpeg)
            .expect("encode test jpeg");
        out
    }

    /// Decode bytes back into an image (proving the output is a real image of the stated size).
    fn decode(bytes: &[u8]) -> DynamicImage {
        image::load_from_memory(bytes).expect("the prepared bytes decode")
    }

    /// The prepared dimensions must hold at most `max_pixels` **and** keep the shape.
    fn assert_bounded(prepared: &PreparedImage, source: (u32, u32), max_pixels: u64) {
        let pixels = prepared.width as u64 * prepared.height as u64;
        assert!(pixels <= max_pixels, "{}×{} = {pixels} pixels exceeds the bound", prepared.width, prepared.height);
        // The bound is a budget, so a scaled image should *use* it rather than undershoot wildly.
        assert!(pixels > max_pixels * 99 / 100, "{}×{} = {pixels} wastes the budget", prepared.width, prepared.height);
        let source_ratio = source.0 as f64 / source.1 as f64;
        let ratio = prepared.width as f64 / prepared.height as f64;
        assert!((ratio / source_ratio - 1.0).abs() < 0.002, "aspect ratio drifted: {ratio} vs {source_ratio}");
    }

    #[test]
    fn an_image_inside_the_pixel_bound_is_returned_untouched() {
        // The requirement: an image with no more pixels than the bound keeps *exactly* its bytes —
        // no re-encode, no quality loss, and no work.
        let original = png(800, 600, false);
        let prepared = prepare_default(&original).expect("prepares");
        assert!(!prepared.resized);
        assert_eq!(prepared.bytes, original, "the upload is passed through verbatim");
        assert_eq!((prepared.width, prepared.height), (800, 600));
        assert_eq!(prepared.format, ImageFormat::Png);
        assert_eq!(prepared.media_type(), "image/png");

        // The bound itself is inside the bound (1080×1080 is exactly the budget).
        let at_limit = png(1080, 1080, false);
        let prepared = prepare_default(&at_limit).expect("prepares");
        assert!(!prepared.resized);
        assert_eq!(prepared.bytes, at_limit);

        // **The bound is on the pixel count, not on a side.** A wide, short image well inside the
        // budget is left alone even though a per-side rule would have shrunk it: 2000×500 is
        // 1 000 000 pixels.
        let panorama = png(2000, 500, false);
        let prepared = prepare_default(&panorama).expect("prepares");
        assert!(!prepared.resized, "1 000 000 pixels is inside the 1 166 400 budget");
        assert_eq!(prepared.bytes, panorama);
        // …and the same for a very thin one, which a per-side rule would have mangled.
        let sliver = png(3000, 3, false);
        let prepared = prepare_default(&sliver).expect("prepares");
        assert!(!prepared.resized);
        assert_eq!((prepared.width, prepared.height), (3000, 3));

        // A small image is never *enlarged* to reach the bound.
        let small = png(64, 32, false);
        let prepared = prepare_default(&small).expect("prepares");
        assert!(!prepared.resized);
        assert_eq!((prepared.width, prepared.height), (64, 32));
    }

    #[test]
    fn an_oversized_image_is_scaled_by_area_to_the_budget() {
        const BUDGET: u64 = DEFAULT_MAX_PIXELS;

        // Landscape: 2 420 000 pixels, so the scale is √(1 166 400 / 2 420 000) ≈ 0.694.
        let prepared = prepare_default(&png(2200, 1100, false)).expect("prepares");
        assert!(prepared.resized);
        assert_eq!((prepared.width, prepared.height), (1527, 763));
        assert_bounded(&prepared, (2200, 1100), BUDGET);
        assert_eq!(prepared.format, ImageFormat::Png, "PNG in, PNG out");
        assert_eq!((decode(&prepared.bytes).width(), decode(&prepared.bytes).height()), (1527, 763));

        // Portrait: the same budget, the same ratio the other way up.
        let prepared = prepare_default(&png(1100, 2200, false)).expect("prepares");
        assert_eq!((prepared.width, prepared.height), (763, 1527));
        assert_bounded(&prepared, (1100, 2200), BUDGET);

        // Square: exactly the budget, both sides at 1080.
        let prepared = prepare_default(&png(2160, 2160, false)).expect("prepares");
        assert_eq!((prepared.width, prepared.height), (1080, 1080));
        assert_eq!(prepared.width as u64 * prepared.height as u64, BUDGET);

        // Wide: a 3:1 image spends the same budget on a wider, shorter result.
        let prepared = prepare_default(&png(2160, 720, false)).expect("prepares");
        assert_eq!((prepared.width, prepared.height), (1870, 623));
        assert_bounded(&prepared, (2160, 720), BUDGET);

        // The operator's own screenshot shape (1920×706) lands just under the budget.
        let prepared = prepare_default(&png(1920, 706, false)).expect("prepares");
        assert_eq!((prepared.width, prepared.height), (1781, 654));
        assert_bounded(&prepared, (1920, 706), BUDGET);

        // A single pixel over the budget is still scaled — and the result never exceeds it.
        let prepared = prepare_default(&png(1081, 1080, false)).expect("prepares");
        assert!(prepared.resized);
        assert_eq!((prepared.width, prepared.height), (1080, 1079));
        assert_bounded(&prepared, (1081, 1080), BUDGET);
    }

    #[test]
    fn a_photograph_becomes_jpeg_and_a_transparent_image_stays_png() {
        // A large opaque JPEG stays JPEG (no pointless re-encode to PNG).
        let photo = prepare_default(&jpeg(2200, 1100)).expect("prepares");
        assert_eq!((photo.width, photo.height), (1527, 763));
        assert_eq!(photo.format, ImageFormat::Jpeg);
        assert_eq!(photo.media_type(), "image/jpeg");
        assert_eq!(photo.extension(), "jpg");

        // A PNG with real transparency keeps it: JPEG has no alpha channel, so it must not be used.
        let prepared = prepare_default(&png(1600, 800, true)).expect("prepares");
        assert_eq!(prepared.format, ImageFormat::Png);
        let whole = decode(&prepared.bytes);
        assert!(whole.color().has_alpha(), "the alpha channel survives");
        let decoded = whole.to_rgba8();
        // A pixel well inside the transparent band is still fully transparent (the band is far
        // wider than the filter's support, so its interior is untouched).
        assert_eq!(decoded.get_pixel(100, decoded.height() / 2).0[3], 0, "the transparent band is still transparent");
        // …and a pixel from the opaque side is still opaque.
        assert_eq!(decoded.get_pixel(decoded.width() - 10, decoded.height() / 2).0[3], 255);

        // A *fully opaque* PNG still keeps PNG (a lossless source stays lossless)…
        let opaque = prepare_default(&png(1600, 800, false)).expect("prepares");
        assert_eq!(opaque.format, ImageFormat::Png);
    }

    #[test]
    fn the_byte_ceiling_is_enforced_before_decoding() {
        let original = png(100, 100, false);
        let prepared = prepare_with_limits(&original, DEFAULT_MAX_PIXELS, original.len()).expect("at the ceiling");
        assert_eq!(prepared.bytes, original);
        let error = prepare_with_limits(&original, DEFAULT_MAX_PIXELS, original.len() - 1).expect_err("over the ceiling");
        assert!(matches!(error, ImageError::TooLarge { .. }), "{error:?}");
        assert!(error.to_string().contains("too large"), "{error}");
    }

    #[test]
    fn unsupported_and_corrupt_inputs_are_refused() {
        assert!(matches!(prepare_default(b"not an image"), Err(ImageError::Unsupported)));
        assert!(matches!(prepare_default(&[]), Err(ImageError::Unsupported)));
        // A valid PNG signature with nothing behind it reads as a decode failure, not a format one.
        let truncated = b"\x89PNG\r\n\x1a\n\x00\x00\x00".to_vec();
        assert!(matches!(prepare_default(&truncated), Err(ImageError::Decode(_))));
    }

    #[test]
    fn formats_are_decided_by_magic_bytes() {
        assert_eq!(detect_format(b"\x89PNG\r\n\x1a\nrest"), Some(ImageFormat::Png));
        assert_eq!(detect_format(b"\xFF\xD8\xFF\xE0"), Some(ImageFormat::Jpeg));
        assert_eq!(detect_format(b"GIF89a"), Some(ImageFormat::Gif));
        assert_eq!(detect_format(b"RIFF\x00\x00\x00\x00WEBPVP8 "), Some(ImageFormat::Webp));
        assert_eq!(detect_format(b"RIFF\x00\x00\x00\x00WAVEfmt "), None, "RIFF alone is not WebP");
        assert_eq!(detect_format(b"\x89PNG"), None, "a short signature is not enough");
        assert_eq!(ImageFormat::Jpeg.media_type(), "image/jpeg");
        assert_eq!(ImageFormat::Gif.extension(), "gif");
        assert_eq!(ImageFormat::Webp.media_type(), "image/webp");
    }
}
