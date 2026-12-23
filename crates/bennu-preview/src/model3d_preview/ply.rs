//! Stanford PLY 解析器（支持 ASCII、Binary Little-Endian、Binary Big-Endian）。
//! 同时支持带面网格与无面彩色点云（如激光雷达 / 三维扫描）。

use glam::Vec3;

use super::{
    Model3dFormat, Model3dScene, SceneBuilder, DEFAULT_BASE_COLOR, MAX_PARSED_VERTICES, NO_TEXTURE,
};

const MAX_PLY_FACES: usize = 32_000_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PlyEncoding {
    Ascii,
    BinaryLe,
    BinaryBe,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScalarType {
    I8,
    U8,
    I16,
    U16,
    I32,
    U32,
    F32,
    F64,
}

impl ScalarType {
    fn from_name(name: &str) -> Option<Self> {
        match name {
            "char" | "int8" => Some(Self::I8),
            "uchar" | "uint8" => Some(Self::U8),
            "short" | "int16" => Some(Self::I16),
            "ushort" | "uint16" => Some(Self::U16),
            "int" | "int32" => Some(Self::I32),
            "uint" | "uint32" => Some(Self::U32),
            "float" | "float32" => Some(Self::F32),
            "double" | "float64" => Some(Self::F64),
            _ => None,
        }
    }

    fn is_integer(self) -> bool {
        !matches!(self, Self::F32 | Self::F64)
    }

    fn byte_len(self) -> usize {
        match self {
            Self::I8 | Self::U8 => 1,
            Self::I16 | Self::U16 => 2,
            Self::I32 | Self::U32 | Self::F32 => 4,
            Self::F64 => 8,
        }
    }
}

#[derive(Debug, Clone)]
enum PlyProperty {
    Scalar {
        kind: ScalarType,
        name: String,
    },
    List {
        count_kind: ScalarType,
        item_kind: ScalarType,
        name: String,
    },
}

#[derive(Debug, Clone)]
struct PlyElement {
    name: String,
    count: usize,
    properties: Vec<PlyProperty>,
}

pub(crate) fn parse_ply(bytes: &[u8]) -> Result<Model3dScene, String> {
    let (header_end, header_text) = split_ply_header(bytes)?;
    let mut lines = header_text.lines();
    let first = lines
        .next()
        .map(str::trim)
        .ok_or_else(|| "empty PLY file".to_owned())?;
    if first != "ply" {
        return Err("missing PLY magic header".to_owned());
    }

    let mut encoding: Option<PlyEncoding> = None;
    let mut elements: Vec<PlyElement> = Vec::new();

    for raw_line in lines {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with("comment") || line.starts_with("obj_info") {
            continue;
        }
        if line == "end_header" {
            break;
        }
        let parts: Vec<&str> = line.split_whitespace().collect();
        match parts.as_slice() {
            ["format", fmt, ..] => {
                encoding = match *fmt {
                    "ascii" => Some(PlyEncoding::Ascii),
                    "binary_little_endian" => Some(PlyEncoding::BinaryLe),
                    "binary_big_endian" => Some(PlyEncoding::BinaryBe),
                    other => return Err(format!("unsupported PLY format '{other}'")),
                };
            }
            ["element", name, count_str] => {
                let count: usize = count_str
                    .parse()
                    .map_err(|_| format!("invalid PLY element count '{count_str}'"))?;
                if *name == "vertex" && count > MAX_PARSED_VERTICES {
                    return Err("PLY vertex count exceeds safety limit".to_owned());
                }
                if *name == "face" && count > MAX_PLY_FACES {
                    return Err("PLY face count exceeds safety limit".to_owned());
                }
                elements.push(PlyElement {
                    name: (*name).to_owned(),
                    count,
                    properties: Vec::new(),
                });
            }
            ["property", "list", count_ty, item_ty, name] => {
                let Some(el) = elements.last_mut() else {
                    return Err("PLY property before element".to_owned());
                };
                let count_kind = ScalarType::from_name(count_ty)
                    .ok_or_else(|| format!("unknown PLY type '{count_ty}'"))?;
                let item_kind = ScalarType::from_name(item_ty)
                    .ok_or_else(|| format!("unknown PLY type '{item_ty}'"))?;
                el.properties.push(PlyProperty::List {
                    count_kind,
                    item_kind,
                    name: (*name).to_owned(),
                });
            }
            ["property", ty, name] => {
                let Some(el) = elements.last_mut() else {
                    return Err("PLY property before element".to_owned());
                };
                let kind =
                    ScalarType::from_name(ty).ok_or_else(|| format!("unknown PLY type '{ty}'"))?;
                el.properties.push(PlyProperty::Scalar {
                    kind,
                    name: (*name).to_owned(),
                });
            }
            _ => {}
        }
    }

    let encoding = encoding.ok_or_else(|| "PLY header missing format".to_owned())?;
    let body = &bytes[header_end..];
    let mut builder = SceneBuilder::new(Model3dFormat::Ply);
    builder.meshes = 1;

    match encoding {
        PlyEncoding::Ascii => parse_ply_ascii(body, &elements, &mut builder)?,
        PlyEncoding::BinaryLe => parse_ply_binary(body, &elements, true, &mut builder)?,
        PlyEncoding::BinaryBe => parse_ply_binary(body, &elements, false, &mut builder)?,
    }

    builder.finish()
}

fn split_ply_header(bytes: &[u8]) -> Result<(usize, String), String> {
    let scan_len = bytes.len().min(64 * 1024);
    let prefix = &bytes[..scan_len];
    let needle = b"end_header";
    let mut pos = 0;
    while pos + needle.len() <= prefix.len() {
        if &prefix[pos..pos + needle.len()] == needle {
            let mut end = pos + needle.len();
            if end < bytes.len() && bytes[end] == b'\r' {
                end += 1;
            }
            if end < bytes.len() && bytes[end] == b'\n' {
                end += 1;
            }
            let text = String::from_utf8_lossy(&bytes[..end]).into_owned();
            return Ok((end, text));
        }
        pos += 1;
    }
    Err("PLY header missing end_header".to_owned())
}

fn parse_ply_ascii(
    body: &[u8],
    elements: &[PlyElement],
    builder: &mut SceneBuilder,
) -> Result<(), String> {
    let text = String::from_utf8_lossy(body);
    let mut lines = text.lines().filter(|l| !l.trim().is_empty());

    for el in elements {
        if el.name == "vertex" {
            for _ in 0..el.count {
                let line = lines
                    .next()
                    .ok_or_else(|| "unexpected end of ASCII PLY vertices".to_owned())?;
                let mut tokens = line.split_whitespace();
                let mut pos = Vec3::ZERO;
                let mut normal = Vec3::ZERO;
                let mut has_normal = false;
                let mut color = DEFAULT_BASE_COLOR;
                let mut has_color = false;

                for prop in &el.properties {
                    match prop {
                        PlyProperty::Scalar { kind, name } => {
                            let val = tokens
                                .next()
                                .and_then(|t| t.parse::<f64>().ok())
                                .unwrap_or(0.0);
                            apply_vertex_field(
                                name,
                                *kind,
                                val,
                                &mut pos,
                                &mut normal,
                                &mut has_normal,
                                &mut color,
                                &mut has_color,
                            );
                        }
                        PlyProperty::List { .. } => {
                            let n = tokens
                                .next()
                                .and_then(|t| t.parse::<usize>().ok())
                                .unwrap_or(0);
                            for _ in 0..n {
                                let _ = tokens.next();
                            }
                        }
                    }
                }
                builder.push_vertex(pos, has_normal.then_some(normal), color, [0.0, 0.0])?;
            }
        } else if el.name == "face" {
            let mut indices = Vec::with_capacity(8);
            for _ in 0..el.count {
                let Some(line) = lines.next() else {
                    break;
                };
                let mut tokens = line.split_whitespace();
                for prop in &el.properties {
                    match prop {
                        PlyProperty::List { name, .. } => {
                            let n = tokens
                                .next()
                                .and_then(|t| t.parse::<usize>().ok())
                                .unwrap_or(0)
                                .min(1024);
                            indices.clear();
                            for _ in 0..n {
                                if let Some(v) = tokens.next().and_then(|t| t.parse::<u32>().ok()) {
                                    indices.push(v);
                                }
                            }
                            if is_face_index_prop(name) && indices.len() >= 3 {
                                let v0 = indices[0];
                                for i in 1..indices.len() - 1 {
                                    builder.push_triangle(v0, indices[i], indices[i + 1], NO_TEXTURE)?;
                                }
                            }
                        }
                        PlyProperty::Scalar { .. } => {
                            let _ = tokens.next();
                        }
                    }
                }
            }
        } else {
            for _ in 0..el.count {
                let _ = lines.next();
            }
        }
    }
    Ok(())
}

fn parse_ply_binary(
    body: &[u8],
    elements: &[PlyElement],
    little_endian: bool,
    builder: &mut SceneBuilder,
) -> Result<(), String> {
    let mut cursor = 0usize;

    for el in elements {
        if el.name == "vertex" {
            for _ in 0..el.count {
                let mut pos = Vec3::ZERO;
                let mut normal = Vec3::ZERO;
                let mut has_normal = false;
                let mut color = DEFAULT_BASE_COLOR;
                let mut has_color = false;

                for prop in &el.properties {
                    match prop {
                        PlyProperty::Scalar { kind, name } => {
                            let val = read_scalar(body, &mut cursor, *kind, little_endian)?;
                            apply_vertex_field(
                                name,
                                *kind,
                                val,
                                &mut pos,
                                &mut normal,
                                &mut has_normal,
                                &mut color,
                                &mut has_color,
                            );
                        }
                        PlyProperty::List {
                            count_kind,
                            item_kind,
                            ..
                        } => {
                            let n =
                                read_scalar(body, &mut cursor, *count_kind, little_endian)? as usize;
                            let skip = n
                                .checked_mul(item_kind.byte_len())
                                .ok_or_else(|| "PLY list overflow".to_owned())?;
                            advance_checked(body, &mut cursor, skip)?;
                        }
                    }
                }
                builder.push_vertex(pos, has_normal.then_some(normal), color, [0.0, 0.0])?;
            }
        } else if el.name == "face" {
            let mut indices = Vec::with_capacity(8);
            for _ in 0..el.count {
                for prop in &el.properties {
                    match prop {
                        PlyProperty::List {
                            count_kind,
                            item_kind,
                            name,
                        } => {
                            let n =
                                read_scalar(body, &mut cursor, *count_kind, little_endian)? as usize;
                            if n > 4096 {
                                return Err("PLY polygon has too many vertices".to_owned());
                            }
                            indices.clear();
                            for _ in 0..n {
                                let v = read_scalar(body, &mut cursor, *item_kind, little_endian)?;
                                indices.push(v.max(0.0) as u32);
                            }
                            if is_face_index_prop(name) && indices.len() >= 3 {
                                let v0 = indices[0];
                                for i in 1..indices.len() - 1 {
                                    builder.push_triangle(v0, indices[i], indices[i + 1], NO_TEXTURE)?;
                                }
                            }
                        }
                        PlyProperty::Scalar { kind, .. } => {
                            advance_checked(body, &mut cursor, kind.byte_len())?;
                        }
                    }
                }
            }
        } else {
            // 跳过其他未知元素（如 edge / camera）
            for _ in 0..el.count {
                for prop in &el.properties {
                    match prop {
                        PlyProperty::Scalar { kind, .. } => {
                            advance_checked(body, &mut cursor, kind.byte_len())?;
                        }
                        PlyProperty::List {
                            count_kind,
                            item_kind,
                            ..
                        } => {
                            let n =
                                read_scalar(body, &mut cursor, *count_kind, little_endian)? as usize;
                            let skip = n
                                .checked_mul(item_kind.byte_len())
                                .ok_or_else(|| "PLY list overflow".to_owned())?;
                            advance_checked(body, &mut cursor, skip)?;
                        }
                    }
                }
            }
        }
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn apply_vertex_field(
    name: &str,
    kind: ScalarType,
    val: f64,
    pos: &mut Vec3,
    normal: &mut Vec3,
    has_normal: &mut bool,
    color: &mut [f32; 3],
    has_color: &mut bool,
) {
    let color_val = |v: f64| -> f32 {
        if kind.is_integer() || v > 1.0 {
            (v as f32 / 255.0).clamp(0.0, 1.0)
        } else {
            (v as f32).clamp(0.0, 1.0)
        }
    };
    match name {
        "x" => pos.x = val as f32,
        "y" => pos.y = val as f32,
        "z" => pos.z = val as f32,
        "nx" => {
            normal.x = val as f32;
            *has_normal = true;
        }
        "ny" => {
            normal.y = val as f32;
            *has_normal = true;
        }
        "nz" => {
            normal.z = val as f32;
            *has_normal = true;
        }
        "red" | "r" | "diffuse_red" => {
            color[0] = color_val(val);
            *has_color = true;
        }
        "green" | "g" | "diffuse_green" => {
            color[1] = color_val(val);
            *has_color = true;
        }
        "blue" | "b" | "diffuse_blue" => {
            color[2] = color_val(val);
            *has_color = true;
        }
        _ => {}
    }
}

fn is_face_index_prop(name: &str) -> bool {
    matches!(name, "vertex_indices" | "vertex_index" | "indices")
}

fn advance_checked(data: &[u8], cursor: &mut usize, n: usize) -> Result<(), String> {
    let end = cursor
        .checked_add(n)
        .ok_or_else(|| "PLY binary cursor overflow".to_owned())?;
    if end > data.len() {
        return Err("unexpected end of binary PLY data".to_owned());
    }
    *cursor = end;
    Ok(())
}

fn read_scalar(
    data: &[u8],
    cursor: &mut usize,
    kind: ScalarType,
    le: bool,
) -> Result<f64, String> {
    let start = *cursor;
    advance_checked(data, cursor, kind.byte_len())?;
    let s = &data[start..*cursor];
    Ok(match (kind, le) {
        (ScalarType::I8, _) => (s[0] as i8) as f64,
        (ScalarType::U8, _) => s[0] as f64,
        (ScalarType::I16, true) => i16::from_le_bytes(s.try_into().unwrap()) as f64,
        (ScalarType::I16, false) => i16::from_be_bytes(s.try_into().unwrap()) as f64,
        (ScalarType::U16, true) => u16::from_le_bytes(s.try_into().unwrap()) as f64,
        (ScalarType::U16, false) => u16::from_be_bytes(s.try_into().unwrap()) as f64,
        (ScalarType::I32, true) => i32::from_le_bytes(s.try_into().unwrap()) as f64,
        (ScalarType::I32, false) => i32::from_be_bytes(s.try_into().unwrap()) as f64,
        (ScalarType::U32, true) => u32::from_le_bytes(s.try_into().unwrap()) as f64,
        (ScalarType::U32, false) => u32::from_be_bytes(s.try_into().unwrap()) as f64,
        (ScalarType::F32, true) => f32::from_le_bytes(s.try_into().unwrap()) as f64,
        (ScalarType::F32, false) => f32::from_be_bytes(s.try_into().unwrap()) as f64,
        (ScalarType::F64, true) => f64::from_le_bytes(s.try_into().unwrap()),
        (ScalarType::F64, false) => f64::from_be_bytes(s.try_into().unwrap()),
    })
}
