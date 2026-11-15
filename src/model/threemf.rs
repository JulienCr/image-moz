//! 3MF loader: a small event parser rather than the `threemf` crate, which rejects
//! Bambu/Orca files and ignores the production extension's `p:path` references.

use std::collections::HashMap;
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek};
use std::path::Path;

use glam::{Mat4, Vec3};
use image::RgbaImage;
use quick_xml::Reader;
use quick_xml::events::{BytesStart, Event};
use zip::ZipArchive;

use super::{DEFAULT_COLOR, Material, ModelError, Primitive, Scene, UpAxis, Vertex};

const MAX_COMPONENT_DEPTH: usize = 16;
/// Ceiling on component visits plus instantiated mesh vertices, so a fan-out cannot exhaust memory.
const MAX_INSTANCE_COST: usize = 20_000_000;
const MAX_PARTS: usize = 1024;
/// Cap on the inflated size of one zip entry, against zip bombs.
const MAX_ENTRY_BYTES: u64 = 1 << 30;
const DEFAULT_ROOT: &str = "3D/3dmodel.model";
/// Embedded previews, best first.
const THUMBNAILS: [&str; 3] = [
    "Auxiliaries/.thumbnails/thumbnail_middle.png",
    "Metadata/plate_1.png",
    "Auxiliaries/.thumbnails/thumbnail_3mf.png",
];

struct Mesh {
    vertices: Vec<[f64; 3]>,
    triangles: Vec<[usize; 3]>,
}

/// A `<component>` or a build `<item>`.
struct Reference {
    objectid: usize,
    /// Zip path of the part holding the object; `None` means the current part.
    path: Option<String>,
    transform: Option<[f64; 12]>,
}

#[derive(Default)]
struct Object {
    mesh: Option<Mesh>,
    components: Vec<Reference>,
}

/// One `.model` part of the package; object ids are only unique within a part.
#[derive(Default)]
struct Part {
    objects: HashMap<usize, Object>,
    items: Vec<Reference>,
}

fn parse_err(msg: impl Into<String>) -> ModelError {
    ModelError::Parse(msg.into())
}

fn xml_err(e: impl std::fmt::Display) -> ModelError {
    parse_err(format!("3MF: {e}"))
}

fn attr(e: &BytesStart, name: &str) -> Result<Option<String>, ModelError> {
    for a in e.attributes() {
        let a = a.map_err(xml_err)?;
        if a.key.local_name().as_ref() == name {
            return Ok(Some(a.normalized_value(quick_xml::XmlVersion::Implicit1_0).map_err(xml_err)?.into_owned()));
        }
    }
    Ok(None)
}

fn num<T: std::str::FromStr>(e: &BytesStart, name: &str) -> Result<T, ModelError> {
    attr(e, name)?
        .and_then(|v| v.trim().parse().ok())
        .ok_or_else(|| parse_err(format!("3MF attribute `{name}` missing or invalid")))
}

fn reference(e: &BytesStart) -> Result<Reference, ModelError> {
    let transform = match attr(e, "transform")? {
        None => None,
        Some(raw) => {
            let values: Vec<f64> = raw.split_whitespace().filter_map(|v| v.parse().ok()).collect();
            Some(<[f64; 12]>::try_from(values).map_err(|_| parse_err("3MF transform needs 12 numbers"))?)
        }
    };
    Ok(Reference {
        objectid: num(e, "objectid")?,
        path: attr(e, "path")?.map(|p| p.trim_start_matches('/').to_string()),
        transform,
    })
}

/// Element names are matched without their namespace prefix, and everything unknown
/// (metadata, materials, vendor extensions) is skipped wherever it appears.
fn parse_part(xml: impl BufRead) -> Result<Part, ModelError> {
    let mut reader = Reader::from_reader(xml);
    let mut part = Part::default();
    let mut buf = Vec::new();
    let mut current: Option<(usize, Object)> = None;
    loop {
        let event = reader.read_event_into(&mut buf).map_err(xml_err)?;
        let empty = matches!(event, Event::Empty(_));
        match event {
            Event::Eof => return Ok(part),
            Event::End(e) if e.local_name().as_ref() == "object" => {
                if let Some((id, object)) = current.take() {
                    part.objects.insert(id, object);
                }
            }
            Event::Start(e) | Event::Empty(e) => match (e.local_name().as_ref(), current.as_mut()) {
                ("object", _) if empty => {
                    part.objects.insert(num(&e, "id")?, Object::default());
                }
                ("object", _) => current = Some((num(&e, "id")?, Object::default())),
                ("mesh", Some((_, o))) => {
                    o.mesh = Some(Mesh { vertices: Vec::new(), triangles: Vec::new() });
                }
                ("vertex", Some((_, Object { mesh: Some(m), .. }))) => {
                    m.vertices.push([num(&e, "x")?, num(&e, "y")?, num(&e, "z")?]);
                }
                ("triangle", Some((_, Object { mesh: Some(m), .. }))) => {
                    m.triangles.push([num(&e, "v1")?, num(&e, "v2")?, num(&e, "v3")?]);
                }
                ("component", Some((_, o))) => o.components.push(reference(&e)?),
                ("item", None) => part.items.push(reference(&e)?),
                _ => {}
            },
            _ => {}
        }
        buf.clear();
    }
}

fn read_part<R: Read + Seek>(zip: &mut ZipArchive<R>, name: &str) -> Result<Part, ModelError> {
    let file = zip.by_name(name).map_err(|e| parse_err(format!("3MF part `{name}`: {e}")))?;
    parse_part(BufReader::new(file.take(MAX_ENTRY_BYTES)))
}

/// The start part named by the package relationships, or the conventional location.
fn root_name<R: Read + Seek>(zip: &mut ZipArchive<R>) -> String {
    let mut xml = String::new();
    if let Ok(rels) = zip.by_name("_rels/.rels") {
        let _ = rels.take(MAX_ENTRY_BYTES).read_to_string(&mut xml);
    }
    let mut reader = Reader::from_str(&xml);
    while let Ok(event) = reader.read_event() {
        match event {
            Event::Start(e) | Event::Empty(e) if e.local_name().as_ref() == "Relationship" => {
                let model = attr(&e, "Type").ok().flatten().is_some_and(|t| t.ends_with("/3dmodel"));
                if let (true, Ok(Some(target))) = (model, attr(&e, "Target")) {
                    return target.trim_start_matches('/').to_string();
                }
            }
            Event::Eof => break,
            _ => {}
        }
    }
    DEFAULT_ROOT.to_string()
}

/// The package: every part reachable from the root through `p:path`; index 0 is the root.
struct Package {
    parts: Vec<Part>,
    names: HashMap<String, usize>,
}

impl Package {
    fn read<R: Read + Seek>(zip: &mut ZipArchive<R>) -> Result<Self, ModelError> {
        let root = root_name(zip);
        let mut package = Package { parts: vec![read_part(zip, &root)?], names: HashMap::from([(root, 0)]) };
        let mut next = 0;
        while next < package.parts.len() {
            let part = &package.parts[next];
            let wanted: Vec<String> = part
                .objects
                .values()
                .flat_map(|o| &o.components)
                .chain(&part.items)
                .filter_map(|c| c.path.clone())
                .collect();
            for name in wanted {
                if package.names.contains_key(&name) {
                    continue;
                }
                if package.parts.len() >= MAX_PARTS {
                    return Err(parse_err("3MF references too many parts"));
                }
                package.parts.push(read_part(zip, &name)?);
                package.names.insert(name, package.parts.len() - 1);
            }
            next += 1;
        }
        Ok(package)
    }

    /// The part a reference made from `from` points into.
    fn resolve(&self, from: usize, r: &Reference) -> Result<usize, ModelError> {
        match &r.path {
            None => Ok(from),
            Some(p) => self
                .names
                .get(p)
                .copied()
                .ok_or_else(|| parse_err(format!("3MF references missing part {p}"))),
        }
    }

    fn object(&self, part: usize, id: usize) -> Result<&Object, ModelError> {
        self.parts[part]
            .objects
            .get(&id)
            .ok_or_else(|| parse_err(format!("3MF references missing object {id}")))
    }
}

/// An object of a part at a nesting depth, shared by every path that reaches it.
type CostMemo = HashMap<(usize, usize, usize), usize>;

/// Visits plus mesh vertices an object expands to, without instantiating anything.
fn cost(pkg: &Package, part: usize, id: usize, depth: usize, memo: &mut CostMemo) -> Result<usize, ModelError> {
    if depth > MAX_COMPONENT_DEPTH {
        return Err(parse_err("3MF components nested too deeply"));
    }
    if let Some(&known) = memo.get(&(part, id, depth)) {
        return Ok(known);
    }
    let object = pkg.object(part, id)?;
    let mut total = 1 + object.mesh.as_ref().map_or(0, |m| m.vertices.len());
    for c in &object.components {
        let child = pkg.resolve(part, c)?;
        total = total.saturating_add(cost(pkg, child, c.objectid, depth + 1, memo)?);
    }
    memo.insert((part, id, depth), total);
    Ok(total)
}

/// Callers have checked the depth and cost with `cost`.
fn add_object(pkg: &Package, scene: &mut Scene, part: usize, id: usize, transform: Mat4) -> Result<(), ModelError> {
    let object = pkg.object(part, id)?;
    if let Some(mesh) = &object.mesh {
        add_mesh(scene, mesh, transform)?;
    }
    for c in &object.components {
        let child = pkg.resolve(part, c)?;
        let local = c.transform.map_or(Mat4::IDENTITY, matrix);
        add_object(pkg, scene, child, c.objectid, transform * local)?;
    }
    Ok(())
}

fn add_mesh(scene: &mut Scene, mesh: &Mesh, transform: Mat4) -> Result<(), ModelError> {
    let too_many = || parse_err("too many vertices");
    let base = u32::try_from(scene.vertices.len()).map_err(|_| too_many())?;
    let count = mesh.vertices.len();
    let mut indices = Vec::with_capacity(mesh.triangles.len() * 3);
    for t in &mesh.triangles {
        for &i in t {
            if i >= count {
                return Err(parse_err("3MF triangle index out of range"));
            }
            indices.push(base + u32::try_from(i).map_err(|_| too_many())?);
        }
    }
    for v in &mesh.vertices {
        let p = transform.transform_point3(Vec3::new(v[0] as f32, v[1] as f32, v[2] as f32));
        scene.vertices.push(Vertex {
            position: p.to_array(),
            normal: [0.0; 3],
            uv: [0.0; 2],
        });
    }
    let start = scene.indices.len() as u32;
    let end = start + indices.len() as u32;
    scene.indices.extend(indices);
    scene.primitives.push(Primitive {
        indices: start..end,
        material: 0,
    });
    Ok(())
}

/// 3MF stores a row-vector 4x3 matrix, which is glam's column order read as-is.
fn matrix(m: [f64; 12]) -> Mat4 {
    let f = |i: usize| m[i] as f32;
    Mat4::from_cols_array(&[
        f(0),
        f(1),
        f(2),
        0.0,
        f(3),
        f(4),
        f(5),
        0.0,
        f(6),
        f(7),
        f(8),
        0.0,
        f(9),
        f(10),
        f(11),
        1.0,
    ])
}

pub(super) fn load_3mf(path: &Path) -> Result<Scene, ModelError> {
    let mut zip = ZipArchive::new(BufReader::new(File::open(path)?)).map_err(xml_err)?;
    let pkg = Package::read(&mut zip)?;

    let mut scene = Scene {
        vertices: Vec::new(),
        indices: Vec::new(),
        primitives: Vec::new(),
        materials: vec![Material {
            base_color: DEFAULT_COLOR,
            texture: None,
        }],
        textures: Vec::new(),
        camera: None,
        up: UpAxis::Z,
    };
    let items = &pkg.parts[0].items;
    let (mut memo, mut total) = (CostMemo::new(), 0usize);
    for item in items {
        let part = pkg.resolve(0, item)?;
        total = total.saturating_add(cost(&pkg, part, item.objectid, 0, &mut memo)?);
    }
    if total > MAX_INSTANCE_COST {
        return Err(parse_err("3MF expands to too much geometry"));
    }
    for item in items {
        let part = pkg.resolve(0, item)?;
        let transform = item.transform.map_or(Mat4::IDENTITY, matrix);
        add_object(&pkg, &mut scene, part, item.objectid, transform)?;
    }

    scene.fill_missing_normals();
    Ok(scene)
}

/// The preview slicers embed in the package, if one decodes.
pub(super) fn embedded_thumbnail(path: &Path) -> Option<RgbaImage> {
    let mut zip = ZipArchive::new(BufReader::new(File::open(path).ok()?)).ok()?;
    THUMBNAILS.iter().find_map(|name| {
        let mut bytes = Vec::new();
        zip.by_name(name).ok()?.take(MAX_ENTRY_BYTES).read_to_end(&mut bytes).ok()?;
        image::load_from_memory_with_format(&bytes, image::ImageFormat::Png)
            .ok()
            .map(|i| i.to_rgba8())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn triangle_mesh() -> threemf::Mesh {
        let v = |x, y, z| threemf::model::Vertex { x, y, z };
        threemf::Mesh {
            vertices: threemf::model::Vertices {
                vertex: vec![v(0.0, 0.0, 0.0), v(1.0, 0.0, 0.0), v(0.0, 1.0, 0.0)],
            },
            triangles: threemf::model::Triangles {
                triangle: vec![threemf::model::Triangle {
                    v1: 0,
                    v2: 1,
                    v3: 2,
                }],
            },
        }
    }

    fn write_3mf(path: &Path) {
        threemf::write(File::create(path).unwrap(), triangle_mesh()).unwrap();
    }

    #[test]
    fn threemf_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.3mf");
        write_3mf(&path);
        let scene = load_3mf(&path).unwrap();
        assert_eq!(scene.triangle_count(), 1);
        assert_eq!(scene.up, UpAxis::Z);
        assert_eq!(scene.materials[0].base_color, DEFAULT_COLOR);
    }

    #[test]
    fn truncated_3mf_is_err() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.3mf");
        write_3mf(&path);
        let bytes = std::fs::read(&path).unwrap();
        std::fs::write(&path, &bytes[..bytes.len() / 2]).unwrap();
        assert!(load_3mf(&path).is_err());
    }

    /// A chain of `levels` objects, each listing the next `fan_out` times; the last holds a mesh.
    fn nested_model(levels: usize, fan_out: usize) -> threemf::model::Model {
        let mut model = threemf::model::Model::from(triangle_mesh());
        let leaf = model.resources.object.pop().unwrap();
        let object = |id, components: Vec<usize>| threemf::model::Object {
            id,
            partnumber: None,
            name: None,
            pid: None,
            pindex: None,
            mesh: None,
            components: Some(threemf::model::Components {
                component: components
                    .into_iter()
                    .map(|objectid| threemf::model::Component { objectid, transform: None })
                    .collect(),
            }),
        };
        let leaf_id = levels + 1;
        for id in 1..=levels {
            model.resources.object.push(object(id, vec![id + 1; fan_out]));
        }
        model.resources.object.push(threemf::model::Object { id: leaf_id, ..leaf });
        model.build.item[0].objectid = 1;
        model
    }

    fn write_model(dir: &Path, model: threemf::model::Model) -> std::path::PathBuf {
        let path = dir.join("t.3mf");
        threemf::write(File::create(&path).unwrap(), model).unwrap();
        path
    }

    #[test]
    fn moderate_nesting_loads() {
        let dir = tempfile::tempdir().unwrap();
        let scene = load_3mf(&write_model(dir.path(), nested_model(4, 2))).unwrap();
        assert_eq!(scene.triangle_count(), 16);
    }

    #[test]
    fn exponential_fan_out_is_a_parse_error_without_instantiating() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_model(dir.path(), nested_model(MAX_COMPONENT_DEPTH, 4));
        let start = std::time::Instant::now();
        assert!(matches!(load_3mf(&path), Err(ModelError::Parse(m)) if m.contains("too much geometry")));
        assert!(start.elapsed() < std::time::Duration::from_secs(2));
    }

    #[test]
    fn component_cycle_is_a_parse_error() {
        let dir = tempfile::tempdir().unwrap();
        let mut model = nested_model(1, 1);
        model.resources.object[1].mesh = None;
        model.resources.object[0].components.as_mut().unwrap().component[0].objectid = 1;
        assert!(matches!(load_3mf(&write_model(dir.path(), model)), Err(ModelError::Parse(_))));
    }

    #[test]
    fn build_item_transform_applies() {
        let mut model = threemf::model::Model::from(triangle_mesh());
        // Translate by (10, 0, 0).
        model.build.item[0].transform =
            Some([1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 10.0, 0.0, 0.0]);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.3mf");
        threemf::write(File::create(&path).unwrap(), model).unwrap();

        let scene = load_3mf(&path).unwrap();
        assert_eq!(scene.vertices[0].position, [10.0, 0.0, 0.0]);
    }

    const PRODUCTION_ROOT: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<model unit="millimeter" xmlns="http://schemas.microsoft.com/3dmanufacturing/core/2015/02"
 xmlns:p="http://schemas.microsoft.com/3dmanufacturing/production/2015/06" requiredextensions="p">
 <metadata name="Application">Test</metadata>
 <resources>
  <object id="2" type="model"><components>
   <component p:path="/3D/Objects/object_1.model" objectid="1" transform="1 0 0 0 1 0 0 0 1 0 0 0"/>
  </components></object>
 </resources>
 <build><item objectid="2" transform="1 0 0 0 1 0 0 0 1 10 0 0" printable="1"/></build>
 <metadata name="Description">metadata after build, as Bambu Studio writes it</metadata>
</model>"#;

    /// Object ids repeat across parts: id 2 here is a different, bigger mesh than the root's id 2.
    const PRODUCTION_PART: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<model xmlns="http://schemas.microsoft.com/3dmanufacturing/core/2015/02">
 <resources>
  <object id="1"><mesh>
   <vertices><vertex x="0" y="0" z="0"/><vertex x="1" y="0" z="0"/><vertex x="0" y="1" z="0"/></vertices>
   <triangles><triangle v1="0" v2="1" v3="2"/></triangles>
  </mesh></object>
  <object id="2"><mesh>
   <vertices><vertex x="0" y="0" z="0"/><vertex x="1" y="0" z="0"/><vertex x="0" y="1" z="0"/><vertex x="1" y="1" z="0"/></vertices>
   <triangles><triangle v1="0" v2="1" v3="2"/><triangle v1="1" v2="3" v3="2"/></triangles>
  </mesh></object>
 </resources>
 <build/>
</model>"#;

    fn production_entries() -> Vec<(&'static str, Vec<u8>)> {
        vec![
            ("3D/3dmodel.model", PRODUCTION_ROOT.into()),
            ("3D/Objects/object_1.model", PRODUCTION_PART.into()),
        ]
    }

    #[test]
    fn production_extension_resolves_part_paths() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("p.3mf");
        crate::model::write_zip(&path, &production_entries());
        let scene = load_3mf(&path).unwrap();
        assert_eq!(scene.triangle_count(), 1);
        assert_eq!(scene.vertices[0].position, [10.0, 0.0, 0.0]);
    }

    #[test]
    fn missing_part_is_a_parse_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("p.3mf");
        crate::model::write_zip(&path, &production_entries()[..1]);
        assert!(matches!(load_3mf(&path), Err(ModelError::Parse(_))));
    }

    fn png(color: [u8; 4]) -> Vec<u8> {
        let mut bytes = Vec::new();
        RgbaImage::from_pixel(2, 2, image::Rgba(color))
            .write_to(&mut std::io::Cursor::new(&mut bytes), image::ImageFormat::Png)
            .unwrap();
        bytes
    }

    #[test]
    fn thumbnail_prefers_the_middle_one_then_falls_back() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.3mf");
        let red = [255, 0, 0, 255];
        let green = [0, 255, 0, 255];
        let blue = [0, 0, 255, 255];
        let mut entries = vec![
            ("Auxiliaries/.thumbnails/thumbnail_3mf.png", png(blue)),
            ("Metadata/plate_1.png", png(green)),
            ("Auxiliaries/.thumbnails/thumbnail_middle.png", png(red)),
        ];
        crate::model::write_zip(&path, &entries);
        assert_eq!(embedded_thumbnail(&path).unwrap().get_pixel(0, 0).0, red);
        entries.pop();
        crate::model::write_zip(&path, &entries);
        assert_eq!(embedded_thumbnail(&path).unwrap().get_pixel(0, 0).0, green);
        crate::model::write_zip(&path, &[("a.txt", Vec::new())]);
        assert!(embedded_thumbnail(&path).is_none());
    }
}
