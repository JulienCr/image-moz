//! HEIC/HEIF and AVIF through ImageIO.
//!
//! Safe on any thread: every object is local to the call and released on drop.

use std::path::Path;

use image::RgbaImage;
use objc2::rc::autoreleasepool;
use objc2_core_foundation::{
    CFBoolean, CFDictionary, CFNumber, CFRetained, CFString, CFType, CFURL, CGPoint, CGRect, CGSize,
};
use objc2_core_graphics::{
    CGBitmapContextCreate, CGColorSpace, CGContext, CGImage, CGImageAlphaInfo, kCGColorSpaceSRGB,
};
use objc2_image_io::{
    CGImageSource, kCGImagePropertyOrientation, kCGImagePropertyPixelHeight,
    kCGImagePropertyPixelWidth, kCGImageSourceCreateThumbnailFromImageAlways,
    kCGImageSourceCreateThumbnailWithTransform, kCGImageSourceThumbnailMaxPixelSize,
};

use super::Codec;
use crate::formats::DecodeError;

const MAX_PIXELS: u64 = 1 << 28;

fn unreadable() -> DecodeError {
    DecodeError::SystemImage("Image illisible par macOS".into())
}

struct Primary {
    source: CFRetained<CGImageSource>,
    index: usize,
    /// As displayed, orientation applied.
    size: (u32, u32),
    /// Stored as displayed: no orientation to apply.
    upright: bool,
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
    let turned = matches!(orientation, 5..=8);
    let size = if turned { (height, width) } else { (width, height) };
    Some(Primary { source, index, size, upright: orientation == 1 })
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

/// The full image turned by ImageIO, through a "thumbnail" asked at its own size.
fn oriented(source: &CGImageSource, index: usize, long_side: u32) -> Option<CFRetained<CGImage>> {
    let long_side = CFNumber::new_i64(long_side.into());
    let yes: &CFType = CFBoolean::new(true);
    let keys = unsafe {
        [
            kCGImageSourceCreateThumbnailFromImageAlways,
            kCGImageSourceCreateThumbnailWithTransform,
            kCGImageSourceThumbnailMaxPixelSize,
        ]
    };
    let options = CFDictionary::<CFString, CFType>::from_slices(&keys, &[yes, yes, &long_side]);
    unsafe { source.thumbnail_at_index(index, Some(options.as_opaque())) }
}

fn render(path: &Path) -> Option<RgbaImage> {
    let Primary { source, index, size: (width, height), upright } = open(path)?;
    if u64::from(width) * u64::from(height) > MAX_PIXELS {
        return None;
    }
    // On a small image the thumbnail call hands back the embedded one, which has lost its alpha.
    let image = if upright {
        unsafe { source.image_at_index(index, None) }
    } else {
        oriented(&source, index, width.max(height))
    }?;
    let mut raw = vec![0u8; width as usize * height as usize * 4];
    let space = CGColorSpace::with_name(Some(unsafe { kCGColorSpaceSRGB }))?;
    let context = bitmap_context(&mut raw, width, height, &space)?;
    let area = CGRect::new(CGPoint::ZERO, CGSize::new(width.into(), height.into()));
    CGContext::draw_image(Some(&context), area, Some(&image));
    drop(context);
    unpremultiply(&mut raw);
    RgbaImage::from_raw(width, height, raw)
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
    autoreleasepool(|_| open(path).map(|primary| primary.size)).ok_or_else(unreadable)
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
        let quality = CFNumber::new_f64(1.0);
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

    #[test]
    fn orientation_is_applied() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.heic");
        let srgb = unsafe { kCGColorSpaceSRGB };
        write_heic(&path, (16, 8), srgb, 6, |x, _| if x < 8 { [255, 0, 0, 255] } else { [0, 0, 255, 255] });
        assert_eq!(dimensions(&path, Codec::Heif).unwrap(), (8, 16));
        let image = decode(&path, Codec::Heif).unwrap();
        assert_eq!(image.dimensions(), (8, 16));
        // Rotated a quarter turn clockwise: the left half ends up on top.
        assert_close(image.get_pixel(4, 2), [255, 0, 0, 255], 40);
        assert_close(image.get_pixel(4, 13), [0, 0, 255, 255], 40);
    }

    #[test]
    fn the_full_image_is_decoded_not_the_embedded_thumbnail() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.heic");
        let stripes = |x: u32| if x / 4 % 2 == 0 { 0 } else { 255 };
        let srgb = unsafe { kCGColorSpaceSRGB };
        // Orientation 1 reads the image itself, 3 goes through the thumbnail call.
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
