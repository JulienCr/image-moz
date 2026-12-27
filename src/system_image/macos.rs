//! HEIC/HEIF and AVIF through ImageIO.
//!
//! Safe on any thread: every object is local to the call and released on drop.

use std::path::Path;

use image::RgbaImage;
use objc2::rc::autoreleasepool;
use objc2_core_foundation::{
    CFNumber, CFRetained, CFString, CFType, CFURL, CGAffineTransform, CGPoint, CGRect, CGSize,
};
use objc2_core_graphics::{
    CGBitmapContextCreate, CGColorSpace, CGContext, CGDataProvider, CGImage, CGImageAlphaInfo,
    kCGColorSpaceSRGB,
};
use objc2_image_io::{
    CGImageSource, kCGImagePropertyOrientation, kCGImagePropertyPixelHeight,
    kCGImagePropertyPixelWidth,
};

use super::Codec;
use crate::formats::{DecodeError, MAX_PIXELS};

fn unreadable() -> DecodeError {
    DecodeError::SystemImage("Image illisible par macOS".into())
}

struct Primary {
    source: CFRetained<CGImageSource>,
    index: usize,
    stored: (u32, u32),
    /// EXIF value, 1 to 8.
    orientation: i64,
}

impl Primary {
    /// The size as displayed.
    fn size(&self) -> (u32, u32) {
        let (width, height) = self.stored;
        if matches!(self.orientation, 5..=8) { (height, width) } else { (width, height) }
    }

    /// Maps the stored image onto its displayed place, in Core Graphics' bottom-left coordinates.
    fn transform(&self) -> CGAffineTransform {
        let (w, h) = (f64::from(self.stored.0), f64::from(self.stored.1));
        let (a, b, c, d, tx, ty) = match self.orientation {
            2 => (-1.0, 0.0, 0.0, 1.0, w, 0.0),
            3 => (-1.0, 0.0, 0.0, -1.0, w, h),
            4 => (1.0, 0.0, 0.0, -1.0, 0.0, h),
            5 => (0.0, -1.0, -1.0, 0.0, h, w),
            6 => (0.0, -1.0, 1.0, 0.0, 0.0, w),
            7 => (0.0, 1.0, 1.0, 0.0, 0.0, 0.0),
            8 => (0.0, 1.0, -1.0, 0.0, h, 0.0),
            _ => (1.0, 0.0, 0.0, 1.0, 0.0, 0.0),
        };
        CGAffineTransform { a, b, c, d, tx, ty }
    }
}

fn open(path: &Path) -> Option<Primary> {
    let url = CFURL::from_file_path(path)?;
    let source = unsafe { CGImageSource::with_url(&url, None) }?;
    let index = unsafe { source.primary_image_index() };
    let properties = unsafe { source.properties_at_index(index, None) }?;
    // SAFETY: ImageIO property dictionaries have string keys and CF values.
    let properties = unsafe { properties.cast_unchecked::<CFString, CFType>() };
    let number = |key| properties.get(key)?.downcast_ref::<CFNumber>()?.as_i64();
    let side = |key| u32::try_from(number(key)?).ok().filter(|&side| side > 0);
    let width = side(unsafe { kCGImagePropertyPixelWidth })?;
    let height = side(unsafe { kCGImagePropertyPixelHeight })?;
    let orientation = number(unsafe { kCGImagePropertyOrientation }).unwrap_or(1);
    Some(Primary { source, index, stored: (width, height), orientation })
}

/// An RGBA8 premultiplied context writing into `raw`, which must outlive it.
fn bitmap_context(
    raw: &mut [u8],
    width: u32,
    height: u32,
    space: &CGColorSpace,
) -> Option<CFRetained<CGContext>> {
    assert_eq!(raw.len() as u64, u64::from(width) * u64::from(height) * 4);
    // SAFETY: the buffer holds exactly `height` rows of `width * 4` bytes.
    unsafe {
        CGBitmapContextCreate(
            raw.as_mut_ptr().cast(),
            width as usize,
            height as usize,
            8,
            width as usize * 4,
            Some(space),
            CGImageAlphaInfo::PremultipliedLast.0,
        )
    }
}

fn render(path: &Path) -> Option<RgbaImage> {
    let primary = open(path)?;
    let (width, height) = primary.size();
    if u64::from(width) * u64::from(height) > MAX_PIXELS {
        return None;
    }
    // Not the thumbnail call: it may hand back the embedded thumbnail, which has lost its alpha.
    let image = unsafe { primary.source.image_at_index(primary.index, None) }?;
    to_rgba(&image, (width, height), primary.stored, primary.transform())
}

/// `image`, `stored` pixels large, mapped by `transform` into a straight sRGB RGBA8 image of `size`.
pub(crate) fn to_rgba(
    image: &CGImage,
    (width, height): (u32, u32),
    stored: (u32, u32),
    transform: CGAffineTransform,
) -> Option<RgbaImage> {
    if u64::from(width) * u64::from(height) > MAX_PIXELS {
        return None;
    }
    let mut raw = vec![0u8; width as usize * height as usize * 4];
    let space = CGColorSpace::with_name(Some(unsafe { kCGColorSpaceSRGB }))?;
    let context = bitmap_context(&mut raw, width, height, &space)?;
    CGContext::concat_ctm(Some(&context), transform);
    let (w, h) = stored;
    let area = CGRect::new(CGPoint::ZERO, CGSize::new(w.into(), h.into()));
    let drawn = draw_checked(
        &mut raw,
        |_| CGContext::draw_image(Some(&context), area, Some(image)),
        || CGDataProvider::data(CGImage::data_provider(Some(image)).as_deref()).is_some(),
    );
    drop(context);
    if !drawn {
        return None;
    }
    unpremultiply(&mut raw);
    RgbaImage::from_raw(width, height, raw)
}

/// Runs `draw` on `raw`; false for a truncated file, which draws nothing and has no bytes to `read`.
/// Under load a sound file can draw nothing too: once its bytes are read, a second draw gets them.
fn draw_checked(raw: &mut [u8], mut draw: impl FnMut(&mut [u8]), read: impl FnOnce() -> bool) -> bool {
    draw(raw);
    // Reading decodes a second time: only when nothing was drawn.
    if raw.as_chunks::<4>().0.iter().any(|pixel| pixel[3] != 0) {
        return true;
    }
    let readable = read();
    if readable {
        draw(raw);
    }
    readable
}

fn unpremultiply(raw: &mut [u8]) {
    for pixel in raw.as_chunks_mut::<4>().0 {
        let alpha = u32::from(pixel[3]);
        if alpha != 0 && alpha != 255 {
            for channel in &mut pixel[..3] {
                *channel = ((u32::from(*channel) * 255 + alpha / 2) / alpha).min(255) as u8;
            }
        }
    }
}

// The pools drain what ImageIO autoreleases: decoder threads have none of their own.

pub fn dimensions(path: &Path, _codec: Codec) -> Result<(u32, u32), DecodeError> {
    autoreleasepool(|_| open(path).map(|primary| primary.size())).ok_or_else(unreadable)
}

pub fn decode(path: &Path, _codec: Codec) -> Result<RgbaImage, DecodeError> {
    autoreleasepool(|_| render(path)).ok_or_else(unreadable)
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use image::Rgba;
    use objc2_core_foundation::{CFBoolean, CFDictionary, CFNumber, CFString, CFType, CFURL};
    use objc2_core_graphics::{
        CGBitmapContextCreateImage, CGColorSpace, kCGColorSpaceDisplayP3, kCGColorSpaceSRGB,
    };
    use objc2_image_io::{
        CGImageDestination, CGImageSource, kCGImageDestinationEmbedThumbnail,
        kCGImageDestinationLossyCompressionQuality, kCGImagePropertyOrientation,
    };

    use super::*;

    /// Writes a HEIC whose premultiplied RGBA pixels, in `space`, come from `pixel`.
    fn write_heic(
        path: &Path,
        (width, height): (u32, u32),
        space: &CFString,
        orientation: i32,
        pixel: impl Fn(u32, u32) -> [u8; 4],
    ) {
        let mut raw: Vec<u8> =
            (0..height).flat_map(|y| (0..width).map(move |x| (x, y))).flat_map(|(x, y)| pixel(x, y)).collect();
        let space = CGColorSpace::with_name(Some(space)).unwrap();
        let context = bitmap_context(&mut raw, width, height, &space).unwrap();
        let image = CGBitmapContextCreateImage(Some(&context)).unwrap();
        let url = CFURL::from_file_path(path).unwrap();
        let kind = CFString::from_static_str("public.heic");
        let destination = unsafe { CGImageDestination::with_url(&url, &kind, 1, None) }.unwrap();
        // 1.0 asks for HEVC 4:4:4, which the software encoder lacks when the hardware one is saturated.
        let quality = CFNumber::new_f64(0.99);
        let orientation = CFNumber::new_i32(orientation);
        let keys = unsafe {
            [
                kCGImageDestinationLossyCompressionQuality,
                kCGImagePropertyOrientation,
                kCGImageDestinationEmbedThumbnail,
            ]
        };
        let values: [&CFType; 3] = [&quality, &orientation, CFBoolean::new(true)];
        let properties = CFDictionary::<CFString, CFType>::from_slices(&keys, &values);
        unsafe {
            destination.add_image(&image, Some(properties.as_opaque()));
            assert!(destination.finalize());
        }
    }

    fn assert_close(px: &Rgba<u8>, expected: [u8; 4], tolerance: u8) {
        assert!((0..4).all(|i| px.0[i].abs_diff(expected[i]) <= tolerance), "{px:?} != {expected:?}");
    }

    const RED: [u8; 4] = [255, 0, 0, 255];
    const GREEN: [u8; 4] = [0, 255, 0, 255];
    const BLUE: [u8; 4] = [0, 0, 255, 255];
    const WHITE: [u8; 4] = [255, 255, 255, 255];

    #[test]
    fn orientation_is_applied() {
        // Quadrants as displayed (top left, top right, bottom left, bottom right), per EXIF value.
        let displayed = [
            [RED, GREEN, BLUE, WHITE],
            [GREEN, RED, WHITE, BLUE],
            [WHITE, BLUE, GREEN, RED],
            [BLUE, WHITE, RED, GREEN],
            [RED, BLUE, GREEN, WHITE],
            [BLUE, RED, WHITE, GREEN],
            [WHITE, GREEN, BLUE, RED],
            [GREEN, WHITE, RED, BLUE],
        ];
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.heic");
        let srgb = unsafe { kCGColorSpaceSRGB };
        for (orientation, expected) in (1..).zip(displayed) {
            write_heic(&path, (64, 32), srgb, orientation, |x, y| {
                [[RED, GREEN], [BLUE, WHITE]][usize::from(y >= 16)][usize::from(x >= 32)]
            });
            let (width, height) = if orientation < 5 { (64, 32) } else { (32, 64) };
            assert_eq!(dimensions(&path, Codec::Heif).unwrap(), (width, height), "{orientation}");
            let image = decode(&path, Codec::Heif).unwrap();
            assert_eq!(image.dimensions(), (width, height), "{orientation}");
            for (quadrant, color) in (0..).zip(expected) {
                let x = width / 4 + width / 2 * (quadrant % 2);
                let y = height / 4 + height / 2 * (quadrant / 2);
                let px = image.get_pixel(x, y);
                assert!((0..4).all(|i| px.0[i].abs_diff(color[i]) <= 40), "{orientation}/{quadrant}: {px:?}");
            }
        }
    }

    #[test]
    fn a_rotated_image_keeps_its_transparency() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.heic");
        let srgb = unsafe { kCGColorSpaceSRGB };
        for orientation in 2..=8 {
            write_heic(&path, (64, 32), srgb, orientation, |_, _| [128, 0, 0, 128]);
            assert_close(decode(&path, Codec::Heif).unwrap().get_pixel(10, 10), [255, 0, 0, 128], 6);
        }
    }

    /// Seen under load: ImageIO drew nothing from a sound file, whose bytes then read fine.
    #[test]
    fn a_draw_that_left_nothing_is_run_again_once_the_bytes_are_read() {
        let mut raw = [0u8; 8];
        let mut draws = 0;
        let draw = |raw: &mut [u8]| {
            draws += 1;
            if draws == 2 {
                raw.fill(255);
            }
        };
        assert!(draw_checked(&mut raw, draw, || true));
        assert_eq!(raw, [255; 8]);
        assert!(!draw_checked(&mut [0; 8], |_| {}, || false), "a truncated file has no bytes");
    }

    #[test]
    fn a_fully_transparent_image_is_not_taken_for_a_truncated_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.heic");
        let srgb = unsafe { kCGColorSpaceSRGB };
        write_heic(&path, (64, 64), srgb, 1, |_, _| [0; 4]);
        assert_eq!(decode(&path, Codec::Heif).unwrap().get_pixel(32, 32).0[3], 0);
    }

    /// The header stays readable, so ImageIO hands out an image with no pixels.
    #[test]
    fn a_file_still_being_written_is_unreadable() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.heic");
        let srgb = unsafe { kCGColorSpaceSRGB };
        write_heic(&path, (1024, 1024), srgb, 1, |x, y| [(x / 4) as u8, (y / 4) as u8, 0, 255]);
        let heic = std::fs::read(&path).unwrap();
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/img/tiny.avif");
        let avif = std::fs::read(fixture).unwrap();
        for bytes in [&heic[..heic.len() - 1], &heic[..heic.len() / 2], &avif[..avif.len() - 1]] {
            std::fs::write(&path, bytes).unwrap();
            let result = decode(&path, Codec::Heif).map(|image| image.dimensions());
            assert!(result.is_err(), "{} bytes: {result:?}", bytes.len());
        }
    }

    #[test]
    fn the_full_image_is_decoded_not_the_embedded_thumbnail() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.heic");
        let stripes = |x: u32| if x / 4 % 2 == 0 { 0 } else { 255 };
        let srgb = unsafe { kCGColorSpaceSRGB };
        // The embedded thumbnail must not stand in, upright or turned.
        for orientation in [1, 3] {
            write_heic(&path, (4096, 2048), srgb, orientation, |x, _| [stripes(x), stripes(x), stripes(x), 255]);

            let url = CFURL::from_file_path(&path).unwrap();
            let source = unsafe { CGImageSource::with_url(&url, None) }.unwrap();
            let embedded = unsafe { source.thumbnail_at_index(0, None) }.expect("no embedded thumbnail");
            assert!(CGImage::width(Some(&embedded)) < 4096);

            let image = decode(&path, Codec::Heif).unwrap();
            assert_eq!(image.dimensions(), (4096, 2048));
            for x in [2, 6, 2050, 4093] {
                // A half turn mirrors the columns.
                let v = stripes(if orientation == 1 { x } else { 4095 - x });
                assert_close(image.get_pixel(x, 1000), [v, v, v, 255], 30);
            }
        }
    }

    #[test]
    fn transparency_comes_out_unpremultiplied() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.heic");
        let srgb = unsafe { kCGColorSpaceSRGB };
        write_heic(&path, (64, 64), srgb, 1, |_, _| [128, 0, 0, 128]);
        assert_close(decode(&path, Codec::Heif).unwrap().get_pixel(32, 32), [255, 0, 0, 128], 6);
    }

    #[test]
    fn a_wide_gamut_profile_is_converted_to_srgb() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.heic");
        let p3 = unsafe { kCGColorSpaceDisplayP3 };
        write_heic(&path, (64, 64), p3, 1, |_, _| [200, 100, 50, 255]);
        assert_close(decode(&path, Codec::Heif).unwrap().get_pixel(32, 32), [215, 93, 32, 255], 5);
    }

    #[test]
    fn unreadable_files_say_so_in_french() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.heic");
        let whole = std::fs::read(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/img/tiny.heic")).unwrap();
        for bytes in [&b""[..], b"\0\0\0\x18ftypheic\0\0\0\0mif1heic garbage", &whole[..whole.len() / 2]] {
            std::fs::write(&path, bytes).unwrap();
            let error = decode(&path, Codec::Heif).unwrap_err();
            assert_eq!(error.to_string(), "Image illisible par macOS", "{} bytes", bytes.len());
        }
    }

    #[test]
    fn decodes_on_several_threads_at_once() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/img/tiny.heic");
        let expected = decode(&path, Codec::Heif).unwrap();
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    for _ in 0..10 {
                        assert_eq!(decode(&path, Codec::Heif).unwrap(), expected);
                    }
                });
            }
        });
    }
}
