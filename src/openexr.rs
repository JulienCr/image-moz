//! OpenEXR decoding, including multilayer and multi-part renders without plain `R,G,B`.

use std::fs::File;
use std::io::BufReader;
use std::path::Path;

use exr::block::BlockIndex;
use exr::block::chunk::TileCoordinates;
use exr::block::lines::LineRef;
use exr::block::reader::ChunksReader;
use exr::error::{Error, Result};
use exr::meta::MetaData;
use exr::meta::attribute::SampleType;
use exr::meta::header::Header;
use exr::prelude::f16;
use image::{Rgba, RgbaImage};

use crate::formats::aces_srgb;

/// Same ceiling as the `image` crate's default allocation limit.
const MAX_BYTES: usize = 512 << 20;

/// The channels shown for one file, as indices into the channel list of one part.
struct Selection {
    header: usize,
    color: [usize; 3],
    alpha: Option<usize>,
}

/// Part and channel prefix as one dotted name; empty means plain `R,G,B`.
fn layer_name(headers: &[Header], header: &Header, prefix: &str) -> String {
    let part = match &header.own_attributes.layer_name {
        // Some writers name their only part, which must not demote plain channels.
        Some(name) if headers.len() > 1 => name.to_string(),
        _ => return prefix.to_owned(),
    };
    if prefix.is_empty() {
        part
    } else if prefix == part || prefix.starts_with(&format!("{part}.")) {
        prefix.to_owned()
    } else {
        format!("{part}.{prefix}")
    }
}

fn rank(name: &str) -> u8 {
    match name {
        "" => 0,
        "Composite.Combined" => 1,
        _ if name == "Combined" || name.ends_with(".Combined") => 2,
        _ => 3,
    }
}

/// Best colour layer, else one channel shown as grayscale.
fn select(headers: &[Header]) -> Result<Selection> {
    let flat = || headers.iter().enumerate().filter(|(_, h)| !h.deep);
    let mut best: Option<(u8, Selection)> = None;
    for (index, header) in flat() {
        let names: Vec<String> = header.channels.list.iter().map(|c| c.name.to_string()).collect();
        let find = |wanted: String| names.iter().position(|n| *n == wanted);
        for (red, name) in names.iter().enumerate() {
            let prefix = match name.strip_suffix('R') {
                Some("") => "",
                Some(rest) if rest.ends_with('.') => &rest[..rest.len() - 1],
                _ => continue,
            };
            let dot = if prefix.is_empty() { "" } else { "." };
            let sibling = |suffix: &str| find(format!("{prefix}{dot}{suffix}"));
            let (Some(green), Some(blue)) = (sibling("G"), sibling("B")) else {
                continue;
            };
            let rank = rank(&layer_name(headers, header, prefix));
            if best.as_ref().is_none_or(|(r, _)| rank < *r) {
                let color = [red, green, blue];
                best = Some((rank, Selection { header: index, color, alpha: sibling("A") }));
            }
        }
    }
    if let Some((_, selection)) = best {
        return Ok(selection);
    }
    let luminance = flat().find_map(|(i, h)| {
        h.channels.list.iter().position(|c| c.name.eq("Y")).map(|c| (i, c))
    });
    let (header, channel) = luminance
        .or_else(|| flat().find(|(_, h)| !h.channels.list.is_empty()).map(|(i, _)| (i, 0)))
        .ok_or_else(|| Error::Invalid("no flat channel to display".into()))?;
    Ok(Selection { header, color: [channel; 3], alpha: None })
}

fn display_size(header: &Header) -> Result<(u32, u32)> {
    let size = header.shared_attributes.display_window.size;
    let bytes = size.width().checked_mul(size.height()).and_then(|area| area.checked_mul(4));
    if bytes.is_none_or(|b| b > MAX_BYTES) {
        return Err(Error::Invalid("image too large".into()));
    }
    Ok((size.width() as u32, size.height() as u32))
}

/// Header-only size of the layer `decode` would show.
pub fn dimensions(path: &Path) -> Result<(u32, u32)> {
    let meta = MetaData::read_from_file(path, false)?;
    display_size(&meta.headers[select(&meta.headers)?.header])
}

fn samples(line: &LineRef<'_>, sample_type: SampleType, out: &mut Vec<f32>) -> Result<()> {
    out.clear();
    match sample_type {
        SampleType::F16 => {
            for s in line.read_samples::<f16>() {
                out.push(s?.to_f32());
            }
        }
        SampleType::F32 => {
            for s in line.read_samples::<f32>() {
                out.push(s?);
            }
        }
        SampleType::U32 => {
            for s in line.read_samples::<u32>() {
                out.push(s? as f32);
            }
        }
    }
    Ok(())
}

/// Tone-mapped straight into 8 bits, so no float copy of the image is ever held.
pub fn decode(path: &Path) -> Result<RgbaImage> {
    let reader = exr::block::read(BufReader::new(File::open(path)?), false)?;
    let selection = select(reader.headers())?;
    let header = reader.headers()[selection.header].clone();
    let (width, height) = display_size(&header)?;
    let offset = header.own_attributes.layer_position
        - header.shared_attributes.display_window.position;

    let outside = if selection.alpha.is_some() { 0 } else { 255 };
    let mut image = RgbaImage::from_pixel(width, height, Rgba([0, 0, 0, outside]));

    let wanted = |_: &MetaData, tile: TileCoordinates, block: BlockIndex| {
        block.layer == selection.header && tile.is_largest_resolution_level()
    };
    let mut blocks = reader.filter_chunks(false, wanted)?.sequential_decompressor(false);
    let mut line_samples = Vec::new();
    while let Some(block) = blocks.decompress_next_block() {
        for line in block?.lines(&header.channels) {
            let channel = line.location.channel;
            let is_color = selection.color.contains(&channel);
            if !is_color && selection.alpha != Some(channel) {
                continue;
            }
            let y = line.location.position.y() as i64 + i64::from(offset.y());
            if y < 0 || y >= i64::from(height) {
                continue;
            }
            samples(&line, header.channels.list[channel].sample_type, &mut line_samples)?;
            let left = line.location.position.x() as i64 + i64::from(offset.x());
            for (x, &value) in (left..).zip(&line_samples) {
                if x < 0 || x >= i64::from(width) {
                    continue;
                }
                let pixel = image.get_pixel_mut(x as u32, y as u32);
                if is_color {
                    let mapped = aces_srgb(value);
                    // One channel can feed all three components (grayscale).
                    for (component, &source) in selection.color.iter().enumerate() {
                        if source == channel {
                            pixel.0[component] = mapped;
                        }
                    }
                } else {
                    pixel.0[3] = (value.clamp(0.0, 1.0) * 255.0).round() as u8;
                }
            }
        }
    }
    Ok(image)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::formats;
    use exr::prelude::{
        AnyChannel, AnyChannels, Encoding, FlatSamples, Image, ImageAttributes, IntegerBounds,
        Layer, LayerAttributes, SmallVec, WritableImage,
    };

    /// A part name and its constant-valued channels.
    type Part<'a> = (Option<&'a str>, &'a [(&'a str, f32)]);

    fn write(path: &Path, parts: &[Part]) {
        let layers: SmallVec<[_; 2]> = parts
            .iter()
            .map(|(name, channels)| {
                let channels = channels
                    .iter()
                    .map(|&(n, v)| AnyChannel::new(n, FlatSamples::F32(vec![v; 6])))
                    .collect();
                let attributes = name.map(LayerAttributes::named).unwrap_or_default();
                Layer::new((3, 2), attributes, Encoding::SMALL_LOSSLESS, AnyChannels::sort(channels))
            })
            .collect();
        let attributes = ImageAttributes::new(IntegerBounds::from_dimensions((3, 2)));
        Image::from_layers(attributes, layers).write().to_file(path).unwrap();
    }

    fn shown(parts: &[Part]) -> [u8; 4] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.exr");
        write(&path, parts);
        assert_eq!(formats::dimensions(&path).unwrap(), (3, 2));
        formats::decode(&path).unwrap().image.get_pixel(2, 1).0
    }

    fn mapped(r: f32, g: f32, b: f32, a: u8) -> [u8; 4] {
        [aces_srgb(r), aces_srgb(g), aces_srgb(b), a]
    }

    const LAYERS: &[(&str, f32)] = &[
        ("Composite.Combined.R", 0.1),
        ("Composite.Combined.G", 0.2),
        ("Composite.Combined.B", 0.3),
        ("Composite.Combined.A", 0.5),
        ("A.Normal.R", 0.9),
        ("A.Normal.G", 0.9),
        ("A.Normal.B", 0.9),
        ("ViewLayer.Combined.R", 0.6),
        ("ViewLayer.Combined.G", 0.7),
        ("ViewLayer.Combined.B", 0.8),
        ("ViewLayer.Depth.Z", 0.4),
    ];

    #[test]
    fn multilayer_shows_by_priority() {
        let composite = mapped(0.1, 0.2, 0.3, 128);
        assert_eq!(shown(&[(None, LAYERS)]), composite);
        let mut plain = LAYERS.to_vec();
        plain.extend([("R", 0.05), ("G", 0.15), ("B", 0.25)]);
        assert_eq!(shown(&[(None, &plain)]), mapped(0.05, 0.15, 0.25, 255));
        assert_eq!(shown(&[(None, &LAYERS[4..])]), mapped(0.6, 0.7, 0.8, 255));
        assert_eq!(shown(&[(None, &LAYERS[4..7])]), mapped(0.9, 0.9, 0.9, 255));
        assert_eq!(shown(&[(None, &LAYERS[10..])]), mapped(0.4, 0.4, 0.4, 255));
    }

    #[test]
    fn multipart_prefers_the_combined_part() {
        let normal: &[_] = &[("R", 0.9), ("G", 0.9), ("B", 0.9)];
        let combined: &[_] = &[("R", 0.1), ("G", 0.2), ("B", 0.3)];
        let parts = [(Some("ViewLayer.Normal"), normal), (Some("ViewLayer.Combined"), combined)];
        assert_eq!(shown(&parts), mapped(0.1, 0.2, 0.3, 255));
    }
}
