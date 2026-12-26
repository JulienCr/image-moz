use std::fs::File;
use std::io::{BufReader, Read};
use std::path::Path;
use std::time::Duration;

use image::{ImageFormat, ImageReader, Rgba32FImage, RgbaImage};

use crate::blend::{self, BlendError};
use crate::cgbi::{self, CgbiError};
use crate::model::offscreen::{MODEL_RENDER_SIZE, Offscreen};
use crate::model::{self, ModelError};
use crate::media::reader as media;
use crate::{openexr, photoshop, svg, system_image};

const EXTENSIONS: &[&str] = &[
    "png", "jpg", "jpeg", "webp", "bmp", "gif", "tif", "tiff", "exr", "hdr", "svg", "psd", "heic",
    "heif", "avif",
];
const MODEL_EXTENSIONS: &[&str] = &["glb", "gltf", "obj", "stl", "3mf"];
const VIDEO_EXTENSIONS: &[&str] = &["mp4", "mov", "webm", "mkv"];
const AUDIO_EXTENSIONS: &[&str] = &["wav", "mp3", "ogg"];
const BLEND_EXTENSIONS: &[&str] = &["blend"];

/// Every supported extension, lower case.
pub fn extensions() -> impl Iterator<Item = &'static str> {
    let listed = [EXTENSIONS, MODEL_EXTENSIONS, BLEND_EXTENSIONS, VIDEO_EXTENSIONS, AUDIO_EXTENSIONS];
    listed.into_iter().flatten().copied()
}

/// Largest image the hand-rolled and OS decoders allocate for.
pub(crate) const MAX_PIXELS: u64 = 1 << 28;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum MediaKind {
    Image,
    Model,
    Blend,
    Video,
    Audio,
}

/// A decoded file; `triangles` is set for 3D models, `duration` for audio and video.
pub struct Decoded {
    pub image: RgbaImage,
    pub triangles: Option<u32>,
    pub duration: Option<Duration>,
}

#[derive(Debug, thiserror::Error)]
pub enum DecodeError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("image error: {0}")]
    Image(#[from] image::ImageError),
    #[error("exr error: {0}")]
    Exr(#[from] exr::error::Error),
    #[error("unsupported format")]
    Unsupported,
    #[error("model error: {0}")]
    Model(#[from] ModelError),
    #[error("gpu error: {0}")]
    Gpu(String),
    #[error("blend error: {0}")]
    Blend(#[from] BlendError),
    #[error(transparent)]
    Cgbi(#[from] CgbiError),
    #[error("svg error: {0}")]
    Svg(String),
    #[error("psd error: {0}")]
    Psd(String),
    #[error("{0}")]
    SystemImage(String),
    #[error("Codec manquant : installez « {0} » depuis le Microsoft Store")]
    MissingCodec(&'static str),
    #[error("{0}")]
    Media(String),
    /// The format cannot be read here; the text tells the user why.
    #[error("{0}")]
    Unavailable(String),
    #[error("no embedded preview")]
    NoPreview,
}

fn extension(path: &Path) -> Option<String> {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
}

/// Upper-case type label with aliases merged (`jpeg` is `JPG`, `tiff` is `TIF`).
pub fn type_label(path: &Path) -> Option<String> {
    let ext = extension(path)?;
    Some(match ext.as_str() {
        "jpeg" => "JPG".to_owned(),
        "tiff" => "TIF".to_owned(),
        _ => ext.to_ascii_uppercase(),
    })
}

pub fn kind(path: &Path) -> Option<MediaKind> {
    let ext = extension(path)?;
    if EXTENSIONS.contains(&ext.as_str()) {
        Some(MediaKind::Image)
    } else if MODEL_EXTENSIONS.contains(&ext.as_str()) {
        Some(MediaKind::Model)
    } else if BLEND_EXTENSIONS.contains(&ext.as_str()) {
        Some(MediaKind::Blend)
    } else if VIDEO_EXTENSIONS.contains(&ext.as_str()) {
        Some(MediaKind::Video)
    } else if AUDIO_EXTENSIONS.contains(&ext.as_str()) {
        Some(MediaKind::Audio)
    } else {
        None
    }
}

pub fn is_supported(path: &Path) -> bool {
    kind(path).is_some()
}

/// Upper-case extension shown on tiles of non-image files.
pub fn badge(path: &Path) -> Option<&'static str> {
    match extension(path)?.as_str() {
        "glb" => Some("GLB"),
        "gltf" => Some("GLTF"),
        "obj" => Some("OBJ"),
        "stl" => Some("STL"),
        "3mf" => Some("3MF"),
        "blend" => Some("BLEND"),
        "mp4" => Some("MP4"),
        "mov" => Some("MOV"),
        "webm" => Some("WEBM"),
        "mkv" => Some("MKV"),
        "wav" => Some("WAV"),
        "mp3" => Some("MP3"),
        "ogg" => Some("OGG"),
        _ => None,
    }
}

/// Header-only size; models and audio are reported at their render size without being read.
pub fn dimensions(path: &Path) -> Result<(u32, u32), DecodeError> {
    match kind(path) {
        Some(MediaKind::Model) => Ok((MODEL_RENDER_SIZE, MODEL_RENDER_SIZE)),
        Some(MediaKind::Blend) => Ok(blend_thumbnail(path)?.dimensions()),
        Some(MediaKind::Audio) => Ok(media::WAVEFORM_SIZE),
        Some(MediaKind::Video) => media::video_dimensions(path),
        _ => {
            let head = read_head(path)?;
            match source(path, &head) {
                Source::Psd => photoshop::dimensions(&head),
                Source::System(codec) => system_image::dimensions(path, codec),
                Source::Svg => svg::dimensions(path),
                Source::Raster if cgbi::is_cgbi(&head) => Ok(cgbi::dimensions(&head)?),
                Source::Raster => {
                    let reader = sniffed_reader(path)?;
                    match reader.format() {
                        Some(ImageFormat::OpenExr) => Ok(openexr::dimensions(path)?),
                        _ => Ok(reader.into_dimensions()?),
                    }
                }
            }
        }
    }
}

pub fn decode(path: &Path) -> Result<Decoded, DecodeError> {
    let still = |image| Decoded { image, triangles: None, duration: None };
    match kind(path) {
        None => Err(DecodeError::Unsupported),
        Some(MediaKind::Model) => {
            let scene = match model::load(path) {
                Ok(scene) => scene,
                Err(e) => return model::embedded_preview(path).map(still).ok_or(e.into()),
            };
            let gpu = Offscreen::shared().map_err(DecodeError::Gpu)?;
            let image = gpu.render(&scene, MODEL_RENDER_SIZE).map_err(DecodeError::Gpu)?;
            Ok(Decoded { image, triangles: Some(scene.triangle_count()), duration: None })
        }
        Some(MediaKind::Video) => {
            let (image, duration) = media::video_frame(path)?;
            Ok(Decoded { image, triangles: None, duration })
        }
        Some(MediaKind::Audio) => {
            let (image, duration) = media::waveform(path)?;
            Ok(Decoded { image, triangles: None, duration })
        }
        Some(MediaKind::Blend) => Ok(still(blend_thumbnail(path)?)),
        Some(MediaKind::Image) => {
            let head = read_head(path)?;
            Ok(still(match source(path, &head) {
                Source::Psd => photoshop::decode(path)?,
                Source::System(codec) => system_image::decode(path, codec)?,
                Source::Svg => svg::decode(path)?,
                Source::Raster if cgbi::is_cgbi(&head) => cgbi::decode(&std::fs::read(path)?)?,
                Source::Raster => {
                    let reader = sniffed_reader(path)?;
                    match reader.format() {
                        Some(ImageFormat::OpenExr) => openexr::decode(path)?,
                        Some(ImageFormat::Hdr) => tonemap(&reader.decode()?.to_rgba32f()),
                        _ => reader.decode()?.to_rgba8(),
                    }
                }
            }))
        }
    }
}

/// How an image file is decoded. Chosen from the content: the extension only
/// says the file is an image, and exports often carry a wrong one.
enum Source {
    Psd,
    System(system_image::Codec),
    Svg,
    Raster,
}

fn source(path: &Path, head: &[u8]) -> Source {
    if head.starts_with(b"8BPS") {
        Source::Psd
    } else if let Some(codec) = system_image::Codec::sniff(head) {
        Source::System(codec)
    } else if extension(path).as_deref() == Some("svg") {
        Source::Svg
    } else {
        Source::Raster
    }
}

/// Keeps the extension's format only when the content matches no known signature.
fn sniffed_reader(path: &Path) -> Result<ImageReader<BufReader<File>>, DecodeError> {
    Ok(ImageReader::open(path)?.with_guessed_format()?)
}

fn read_head(path: &Path) -> std::io::Result<Vec<u8>> {
    let mut head = Vec::new();
    std::fs::File::open(path)?.take(64).read_to_end(&mut head)?;
    Ok(head)
}

fn blend_thumbnail(path: &Path) -> Result<RgbaImage, DecodeError> {
    blend::embedded_thumbnail(path)?.ok_or(DecodeError::NoPreview)
}

fn tonemap(src: &Rgba32FImage) -> RgbaImage {
    RgbaImage::from_fn(src.width(), src.height(), |x, y| {
        let p = src.get_pixel(x, y).0;
        image::Rgba([
            aces_srgb(p[0]),
            aces_srgb(p[1]),
            aces_srgb(p[2]),
            (p[3].clamp(0.0, 1.0) * 255.0).round() as u8,
        ])
    })
}

/// ACES filmic tone curve (Narkowicz fit) followed by the sRGB transfer function.
pub fn aces_srgb(linear: f32) -> u8 {
    let x = if linear.is_finite() { linear.max(0.0) } else { 0.0 };
    let aces = ((x * (2.51 * x + 0.03)) / (x * (2.43 * x + 0.59) + 0.14)).clamp(0.0, 1.0);
    let srgb = if aces <= 0.003_130_8 {
        aces * 12.92
    } else {
        1.055 * aces.powf(1.0 / 2.4) - 0.055
    };
    (srgb * 255.0).round() as u8
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::Rgba;

    #[test]
    fn supported_extensions() {
        for ok in [
            "a.png", "a.JPG", "a.jpeg", "a.webp", "a.bmp", "a.gif", "a.tif", "a.tiff", "a.exr",
            "a.hdr", "a.glb", "a.GLTF", "a.obj", "a.stl", "a.3mf", "a.blend", "a.svg", "a.PSD",
            "a.heic", "a.heif", "a.avif", "a.mp4", "a.MOV", "a.webm", "a.mkv", "a.wav", "a.mp3",
            "a.ogg",
        ] {
            assert!(is_supported(Path::new(ok)), "{ok}");
        }
        for no in ["a.txt", "a.psb", "noext", "a.blend1"] {
            assert!(!is_supported(Path::new(no)), "{no}");
        }
    }

    #[test]
    fn the_bundle_declares_every_format() {
        let plist = include_str!("../installer/macos/Info.plist");
        for ext in extensions() {
            assert!(plist.contains(&format!("<string>{ext}</string>")), "{ext}");
        }
    }

    #[test]
    fn decode_png_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.png");
        let src = RgbaImage::from_fn(3, 2, |x, y| Rgba([x as u8 * 40, y as u8 * 90, 7, 200]));
        src.save(&path).unwrap();
        assert_eq!(decode(&path).unwrap().image, src);
    }

    #[test]
    fn decode_truncated_png_is_err() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.png");
        RgbaImage::from_fn(32, 32, |x, y| Rgba([x as u8, y as u8, 0, 255]))
            .save(&path)
            .unwrap();
        let bytes = std::fs::read(&path).unwrap();
        std::fs::write(&path, &bytes[..bytes.len() / 2]).unwrap();
        assert!(decode(&path).is_err());
    }

    #[test]
    fn decode_zero_byte_is_err() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.png");
        std::fs::write(&path, b"").unwrap();
        assert!(decode(&path).is_err());
    }

    #[test]
    fn aces_values() {
        assert_eq!(aces_srgb(0.0), 0);
        assert!((aces_srgb(0.18) as i32 - 141).abs() <= 1, "{}", aces_srgb(0.18));
        assert_eq!(aces_srgb(100.0), 255);
    }

    #[test]
    fn decode_exr_tonemaps() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.exr");
        let src = Rgba32FImage::from_pixel(1, 1, Rgba([0.18, 0.18, 0.18, 1.0]));
        src.save(&path).unwrap();
        let px = decode(&path).unwrap().image.get_pixel(0, 0).0;
        assert!((px[0] as i32 - 141).abs() <= 1, "{px:?}");
        assert_eq!(px[3], 255);
    }

    #[test]
    fn badges() {
        assert_eq!(badge(Path::new("a.Glb")), Some("GLB"));
        assert_eq!(badge(Path::new("a.blend")), Some("BLEND"));
        assert_eq!(badge(Path::new("a.3mf")), Some("3MF"));
        assert_eq!(badge(Path::new("a.png")), None);
        let badges: Vec<_> = ["a.mp4", "a.mov", "a.webm", "a.mkv", "a.wav", "a.mp3", "a.ogg"]
            .iter()
            .map(|name| badge(Path::new(name)).unwrap())
            .collect();
        assert_eq!(badges, ["MP4", "MOV", "WEBM", "MKV", "WAV", "MP3", "OGG"]);
        assert_eq!(kind(Path::new("a.mkv")), Some(MediaKind::Video));
        assert_eq!(kind(Path::new("a.ogg")), Some(MediaKind::Audio));
    }

    #[cfg(windows)]
    fn media_fixture(name: &str) -> std::path::PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/media").join(name)
    }

    #[cfg(windows)]
    #[test]
    fn decode_video_returns_a_frame_and_the_duration() {
        let path = media_fixture("h264_aac.mp4");
        assert_eq!(dimensions(&path).unwrap(), (160, 90));
        let decoded = decode(&path).unwrap();
        assert_eq!(decoded.image.dimensions(), (160, 90));
        assert!(is_close(decoded.image.get_pixel(40, 60), RED, 60));
        assert!(is_close(decoded.image.get_pixel(120, 60), BLUE, 60));
        let seconds = decoded.duration.unwrap().as_secs_f32();
        assert!((0.9..1.2).contains(&seconds), "{seconds}");
        assert_eq!(decoded.triangles, None);
    }

    #[cfg(windows)]
    #[test]
    fn decode_audio_returns_a_waveform_and_dimensions_skip_reading() {
        assert_eq!(dimensions(Path::new("missing.mp3")).unwrap(), media::WAVEFORM_SIZE);
        let decoded = decode(&media_fixture("tone.ogg")).unwrap();
        assert_eq!(decoded.image.dimensions(), media::WAVEFORM_SIZE);
        assert!(decoded.duration.is_some());
    }

    #[cfg(windows)]
    #[test]
    fn corrupt_video_is_a_media_error_in_french() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.mp4");
        std::fs::write(&path, b"not a video at all, only text").unwrap();
        for result in [decode(&path).map(|_| ()), dimensions(&path).map(|_| ())] {
            match result {
                Err(DecodeError::Media(message)) => assert!(message.contains("illisible"), "{message}"),
                other => panic!("unexpected: {other:?}"),
            }
        }
    }

    #[test]
    fn decode_model_reports_triangles() {
        let d = decode(&crate::model::fixture("cube.glb")).unwrap();
        assert_eq!(d.triangles, Some(12));
        assert_eq!(d.image.dimensions(), (MODEL_RENDER_SIZE, MODEL_RENDER_SIZE));
    }

    #[test]
    fn model_dimensions_skip_reading() {
        assert_eq!(
            dimensions(Path::new("missing.glb")).unwrap(),
            (MODEL_RENDER_SIZE, MODEL_RENDER_SIZE)
        );
    }

    #[test]
    fn blend_without_thumbnail_is_no_preview() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.blend");
        let blocks = vec![(*b"REND", vec![0; 16]), (*b"GLOB", vec![0; 8])];
        std::fs::write(&path, blend::synth(b"BLENDER17-01v0501", &blocks, None)).unwrap();
        assert!(matches!(decode(&path), Err(DecodeError::NoPreview)));
        assert!(matches!(dimensions(&path), Err(DecodeError::NoPreview)));
    }

    #[test]
    fn dimensions_reads_header() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.png");
        RgbaImage::new(640, 480).save(&path).unwrap();
        assert_eq!(dimensions(&path).unwrap(), (640, 480));
    }

    fn image_fixture(name: &str) -> std::path::PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/img").join(name)
    }

    fn is_close(px: &Rgba<u8>, expected: [u8; 3], tolerance: i32) -> bool {
        (0..3).all(|i| (px.0[i] as i32 - expected[i] as i32).abs() <= tolerance)
    }

    const RED: [u8; 3] = [255, 0, 0];
    const BLUE: [u8; 3] = [0, 0, 255];

    #[test]
    fn content_wins_over_a_lying_extension() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("preview.png");
        let src = RgbaImage::from_fn(5, 4, |x, y| Rgba([x as u8 * 40, y as u8 * 60, 9, 255]));
        src.save_with_format(&path, image::ImageFormat::WebP).unwrap();
        assert_eq!(&std::fs::read(&path).unwrap()[8..12], b"WEBP");
        assert_eq!(dimensions(&path).unwrap(), (5, 4));
        assert_eq!(decode(&path).unwrap().image, src);
    }

    #[test]
    fn decode_svg_rasterizes_at_a_sharp_size() {
        let path = image_fixture("tiny.svg");
        assert_eq!(dimensions(&path).unwrap(), (1024, 512));
        let image = decode(&path).unwrap().image;
        assert_eq!(image.dimensions(), (1024, 512));
        assert!(is_close(image.get_pixel(10, 10), RED, 0));
        assert!(is_close(image.get_pixel(1000, 500), BLUE, 0));
    }

    #[test]
    fn invalid_svg_is_err() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.svg");
        std::fs::write(&path, b"<html>not an svg</html>").unwrap();
        assert!(matches!(decode(&path), Err(DecodeError::Svg(_))));
        assert!(matches!(dimensions(&path), Err(DecodeError::Svg(_))));
    }

    #[test]
    fn decode_psd_composite() {
        let path = image_fixture("tiny.psd");
        assert_eq!(dimensions(&path).unwrap(), (4, 2));
        let image = decode(&path).unwrap().image;
        assert_eq!(image.dimensions(), (4, 2));
        assert!(is_close(image.get_pixel(0, 0), RED, 0));
        assert!(is_close(image.get_pixel(3, 1), BLUE, 0));
    }

    #[test]
    fn truncated_psd_never_panics() {
        let bytes = std::fs::read(image_fixture("tiny.psd")).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.psd");
        for cut in (0..bytes.len()).step_by(7) {
            std::fs::write(&path, &bytes[..cut]).unwrap();
            // Past the headers the crate tolerates a short pixel section; only a panic would be a bug.
            let decoded = decode(&path);
            assert!(cut >= 140 || decoded.is_err(), "cut at {cut}");
        }
    }

    #[test]
    fn decode_avif_when_the_codec_is_installed() {
        red_and_blue_halves("tiny.avif");
    }

    #[test]
    fn decode_heic_when_the_codec_is_installed() {
        red_and_blue_halves("tiny.heic");
    }

    /// 16x16, left half red. Skipped where the codec is optional, which is never macOS.
    fn red_and_blue_halves(name: &str) {
        let path = image_fixture(name);
        match decode(&path) {
            Err(DecodeError::MissingCodec(name)) => {
                if cfg!(target_os = "macos") {
                    panic!("macOS ships the codec: {name}");
                }
                eprintln!("skipped: no codec on this machine ({name})");
                assert!(matches!(dimensions(&path), Err(DecodeError::MissingCodec(_))));
            }
            Err(e) => panic!("{e}"),
            Ok(d) => {
                assert_eq!(dimensions(&path).unwrap(), (16, 16));
                assert_eq!(d.image.dimensions(), (16, 16));
                assert!(is_close(d.image.get_pixel(2, 8), RED, 40));
                assert!(is_close(d.image.get_pixel(13, 8), BLUE, 40));
            }
        }
    }

    #[test]
    fn corrupt_heif_is_err_and_names_the_codec_when_missing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.heic");
        std::fs::write(&path, b"\0\0\0\x18ftypheic\0\0\0\0mif1heic garbage").unwrap();
        match decode(&path) {
            Err(DecodeError::MissingCodec(name)) => assert!(name.contains("HEIF")),
            Err(DecodeError::SystemImage(_)) => {}
            other => panic!("unexpected: {:?}", other.map(|d| d.image.dimensions())),
        }
    }

    #[test]
    fn broken_3mf_falls_back_to_its_thumbnail() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.3mf");
        let mut png = Vec::new();
        RgbaImage::from_pixel(3, 2, Rgba([1, 2, 3, 255]))
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        crate::model::write_zip(&path, &[("Metadata/plate_1.png", png)]);
        assert_eq!(decode(&path).unwrap().image.dimensions(), (3, 2));
        crate::model::write_zip(&path, &[("a.txt", Vec::new())]);
        assert!(matches!(decode(&path), Err(DecodeError::Model(_))));
    }
}
