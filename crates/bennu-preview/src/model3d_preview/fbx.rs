//! Autodesk FBX 解析器（同时支持二进制 FBX v7.1–v7.7 zlib 压缩数组 与 ASCII FBX）。
//! 支持 Geometry 顶点/多边形三角化、法线、顶点色、Material 漫反射色、Model 层级变换与 Connections。

use std::collections::HashMap;
use std::io::Read;

use flate2::read::ZlibDecoder;
use glam::{EulerRot, Mat3, Mat4, Quat, Vec3};

use super::{Model3dFormat, Model3dScene, SceneBuilder, DEFAULT_BASE_COLOR, NO_TEXTURE};

const BINARY_MAGIC: &[u8; 21] = b"Kaydara FBX Binary  \0";
/// 防止 zlib 压缩炸弹：单个 FBX 数组解压上限 256 MiB。
const MAX_ZLIB_ARRAY_BYTES: usize = 256 * 1024 * 1024;

#[derive(Debug, Default)]
struct FbxGeometry {
    vertices: Vec<f64>,
    polygon_indices: Vec<i32>,
    normals: Vec<f64>,
    normal_indices: Vec<i32>,
    normal_mapping: String,
    normal_ref: String,
    colors: Vec<f64>,
    color_indices: Vec<i32>,
    color_mapping: String,
    color_ref: String,
}

#[derive(Debug, Clone)]
struct FbxModel {
    translation: Vec3,
    rotation_deg: Vec3,
    scaling: Vec3,
}

impl Default for FbxModel {
    fn default() -> Self {
        Self {
            translation: Vec3::ZERO,
            rotation_deg: Vec3::ZERO,
            scaling: Vec3::ONE,
        }
    }
}

impl FbxModel {
    fn local_matrix(&self) -> Mat4 {
        let r = Quat::from_euler(
            EulerRot::XYZ,
            self.rotation_deg.x.to_radians(),
            self.rotation_deg.y.to_radians(),
            self.rotation_deg.z.to_radians(),
        );
        Mat4::from_scale_rotation_translation(self.scaling, r, self.translation)
    }
}

pub(crate) fn parse_fbx(bytes: &[u8]) -> Result<Model3dScene, String> {
    if bytes.len() >= 27 && &bytes[0..21] == BINARY_MAGIC {
        parse_binary_fbx(bytes)
    } else {
        parse_ascii_fbx(bytes)
    }
}

// ============================================================================
// Binary FBX (v7.1 – v7.7)
// ============================================================================

#[derive(Debug)]
enum FbxProp {
    Int(i64),
    Float(f64),
    Str(String),
    F64Array(Vec<f64>),
    I32Array(Vec<i32>),
    Other,
}

impl FbxProp {
    fn as_i64(&self) -> Option<i64> {
        match self {
            Self::Int(v) => Some(*v),
            _ => None,
        }
    }
    fn as_f64(&self) -> Option<f64> {
        match self {
            Self::Float(v) => Some(*v),
            Self::Int(v) => Some(*v as f64),
            _ => None,
        }
    }
    fn as_str(&self) -> Option<&str> {
        match self {
            Self::Str(s) => Some(s.as_str()),
            _ => None,
        }
    }
}

#[derive(Debug)]
struct BinNode {
    name: String,
    props: Vec<FbxProp>,
    children: Vec<BinNode>,
}

fn parse_binary_fbx(bytes: &[u8]) -> Result<Model3dScene, String> {
    let version = u32::from_le_bytes(bytes[23..27].try_into().unwrap());
    let is_64 = version >= 7500;
    let mut cursor = 27usize;
    let mut top_nodes = Vec::new();

    while cursor < bytes.len() {
        match read_bin_node(bytes, &mut cursor, is_64, 0)? {
            Some(node) => top_nodes.push(node),
            None => break,
        }
    }

    let mut geometries: HashMap<i64, FbxGeometry> = HashMap::new();
    let mut geom_order: Vec<i64> = Vec::new();
    let mut models: HashMap<i64, FbxModel> = HashMap::new();
    let mut materials: HashMap<i64, [f32; 3]> = HashMap::new();
    let mut connections: Vec<(i64, i64)> = Vec::new();

    for node in &top_nodes {
        match node.name.as_str() {
            "Objects" => {
                for obj in &node.children {
                    match obj.name.as_str() {
                        "Geometry" => {
                            let id = obj.props.first().and_then(FbxProp::as_i64).unwrap_or(0);
                            let geom = extract_bin_geometry(obj);
                            if !geom.vertices.is_empty() {
                                geom_order.push(id);
                                geometries.insert(id, geom);
                            }
                        }
                        "Model" => {
                            let id = obj.props.first().and_then(FbxProp::as_i64).unwrap_or(0);
                            models.insert(id, extract_bin_model(obj));
                        }
                        "Material" => {
                            let id = obj.props.first().and_then(FbxProp::as_i64).unwrap_or(0);
                            let col = extract_bin_material(obj);
                            materials.insert(id, col);
                        }
                        _ => {}
                    }
                }
            }
            "Connections" => {
                for conn in &node.children {
                    if conn.name == "C" && conn.props.len() >= 3 {
                        if let (Some(child), Some(parent)) =
                            (conn.props[1].as_i64(), conn.props[2].as_i64())
                        {
                            connections.push((child, parent));
                        }
                    }
                }
            }
            _ => {}
        }
    }

    assemble_fbx_scene(&geometries, &geom_order, &models, &materials, &connections)
}

fn read_bin_node(
    data: &[u8],
    cursor: &mut usize,
    is_64: bool,
    depth: usize,
) -> Result<Option<BinNode>, String> {
    if depth > 64 {
        return Err("FBX nesting depth exceeded".to_owned());
    }
    let header_len = if is_64 { 25 } else { 13 };
    if *cursor + header_len > data.len() {
        return Ok(None);
    }

    let (end_offset, num_props, _prop_list_len, name_len) = if is_64 {
        let e = u64::from_le_bytes(data[*cursor..*cursor + 8].try_into().unwrap()) as usize;
        let n = u64::from_le_bytes(data[*cursor + 8..*cursor + 16].try_into().unwrap()) as usize;
        let l = u64::from_le_bytes(data[*cursor + 16..*cursor + 24].try_into().unwrap()) as usize;
        let nl = data[*cursor + 24] as usize;
        *cursor += 25;
        (e, n, l, nl)
    } else {
        let e = u32::from_le_bytes(data[*cursor..*cursor + 4].try_into().unwrap()) as usize;
        let n = u32::from_le_bytes(data[*cursor + 4..*cursor + 8].try_into().unwrap()) as usize;
        let l = u32::from_le_bytes(data[*cursor + 8..*cursor + 12].try_into().unwrap()) as usize;
        let nl = data[*cursor + 12] as usize;
        *cursor += 13;
        (e, n, l, nl)
    };

    if end_offset == 0 {
        return Ok(None);
    }
    if end_offset > data.len() || *cursor + name_len > end_offset {
        return Err("FBX binary node offset out of range".to_owned());
    }
    let name = String::from_utf8_lossy(&data[*cursor..*cursor + name_len]).into_owned();
    *cursor += name_len;

    let mut props = Vec::with_capacity(num_props.min(64));
    for _ in 0..num_props {
        props.push(read_bin_prop(data, cursor, end_offset)?);
    }

    let mut children = Vec::new();
    let null_len = if is_64 { 25 } else { 13 };
    if *cursor < end_offset {
        while *cursor + null_len <= end_offset {
            match read_bin_node(data, cursor, is_64, depth + 1)? {
                Some(child) => children.push(child),
                None => break,
            }
        }
    }
    *cursor = end_offset;
    Ok(Some(BinNode {
        name,
        props,
        children,
    }))
}

fn read_bin_prop(data: &[u8], cursor: &mut usize, limit: usize) -> Result<FbxProp, String> {
    if *cursor >= limit {
        return Err("truncated FBX property".to_owned());
    }
    let code = data[*cursor];
    *cursor += 1;

    let take = |cursor: &mut usize, n: usize| -> Result<&[u8], String> {
        let end = cursor.checked_add(n).ok_or_else(|| "overflow".to_owned())?;
        if end > limit {
            return Err("truncated FBX property payload".to_owned());
        }
        let s = &data[*cursor..end];
        *cursor = end;
        Ok(s)
    };

    Ok(match code {
        b'Y' => FbxProp::Int(i16::from_le_bytes(take(cursor, 2)?.try_into().unwrap()) as i64),
        b'C' => FbxProp::Int(take(cursor, 1)?[0] as i64),
        b'I' => FbxProp::Int(i32::from_le_bytes(take(cursor, 4)?.try_into().unwrap()) as i64),
        b'L' => FbxProp::Int(i64::from_le_bytes(take(cursor, 8)?.try_into().unwrap())),
        b'F' => FbxProp::Float(f32::from_le_bytes(take(cursor, 4)?.try_into().unwrap()) as f64),
        b'D' => FbxProp::Float(f64::from_le_bytes(take(cursor, 8)?.try_into().unwrap())),
        b'S' => {
            let len = u32::from_le_bytes(take(cursor, 4)?.try_into().unwrap()) as usize;
            let raw = take(cursor, len)?;
            FbxProp::Str(String::from_utf8_lossy(raw).into_owned())
        }
        b'R' => {
            let len = u32::from_le_bytes(take(cursor, 4)?.try_into().unwrap()) as usize;
            let _ = take(cursor, len)?;
            FbxProp::Other
        }
        b'f' | b'd' | b'i' | b'l' | b'b' => {
            let count = u32::from_le_bytes(take(cursor, 4)?.try_into().unwrap()) as usize;
            let encoding = u32::from_le_bytes(take(cursor, 4)?.try_into().unwrap());
            let comp_len = u32::from_le_bytes(take(cursor, 4)?.try_into().unwrap()) as usize;
            let raw = take(cursor, comp_len)?;
            let elem_bytes = match code {
                b'b' => 1,
                b'f' | b'i' => 4,
                b'd' | b'l' => 8,
                _ => 1,
            };
            let expected = count
                .checked_mul(elem_bytes)
                .ok_or_else(|| "FBX array size overflow".to_owned())?;
            if expected > MAX_ZLIB_ARRAY_BYTES {
                return Err("FBX array exceeds safety limit".to_owned());
            }
            let owned;
            let decoded: &[u8] = if encoding == 1 {
                let mut dec = ZlibDecoder::new(raw).take((MAX_ZLIB_ARRAY_BYTES + 1) as u64);
                let mut buf = Vec::with_capacity(expected.min(1024 * 1024));
                dec.read_to_end(&mut buf)
                    .map_err(|e| format!("FBX zlib decode failed: {e}"))?;
                if buf.len() > MAX_ZLIB_ARRAY_BYTES {
                    return Err("FBX decompressed array exceeds safety limit".to_owned());
                }
                owned = buf;
                &owned
            } else {
                raw
            };
            match code {
                b'd' => {
                    let vals = decoded
                        .chunks_exact(8)
                        .take(count)
                        .map(|c| f64::from_le_bytes(c.try_into().unwrap()))
                        .collect();
                    FbxProp::F64Array(vals)
                }
                b'f' => {
                    let vals = decoded
                        .chunks_exact(4)
                        .take(count)
                        .map(|c| f32::from_le_bytes(c.try_into().unwrap()) as f64)
                        .collect();
                    FbxProp::F64Array(vals)
                }
                b'i' => {
                    let vals = decoded
                        .chunks_exact(4)
                        .take(count)
                        .map(|c| i32::from_le_bytes(c.try_into().unwrap()))
                        .collect();
                    FbxProp::I32Array(vals)
                }
                b'l' => {
                    let vals = decoded
                        .chunks_exact(8)
                        .take(count)
                        .map(|c| i64::from_le_bytes(c.try_into().unwrap()) as i32)
                        .collect();
                    FbxProp::I32Array(vals)
                }
                _ => FbxProp::Other,
            }
        }
        other => return Err(format!("unknown FBX property code 0x{other:02x}")),
    })
}

fn extract_bin_geometry(node: &BinNode) -> FbxGeometry {
    let mut g = FbxGeometry::default();
    for child in &node.children {
        match child.name.as_str() {
            "Vertices" => {
                if let Some(FbxProp::F64Array(arr)) = child.props.first() {
                    g.vertices = arr.clone();
                }
            }
            "PolygonVertexIndex" => {
                if let Some(FbxProp::I32Array(arr)) = child.props.first() {
                    g.polygon_indices = arr.clone();
                }
            }
            "LayerElementNormal" if g.normals.is_empty() => {
                for sub in &child.children {
                    match sub.name.as_str() {
                        "Normals" => {
                            if let Some(FbxProp::F64Array(arr)) = sub.props.first() {
                                g.normals = arr.clone();
                            }
                        }
                        "NormalsIndex" => {
                            if let Some(FbxProp::I32Array(arr)) = sub.props.first() {
                                g.normal_indices = arr.clone();
                            }
                        }
                        "MappingInformationType" => {
                            if let Some(s) = sub.props.first().and_then(FbxProp::as_str) {
                                g.normal_mapping = s.to_owned();
                            }
                        }
                        "ReferenceInformationType" => {
                            if let Some(s) = sub.props.first().and_then(FbxProp::as_str) {
                                g.normal_ref = s.to_owned();
                            }
                        }
                        _ => {}
                    }
                }
            }
            "LayerElementColor" if g.colors.is_empty() => {
                for sub in &child.children {
                    match sub.name.as_str() {
                        "Colors" => {
                            if let Some(FbxProp::F64Array(arr)) = sub.props.first() {
                                g.colors = arr.clone();
                            }
                        }
                        "ColorIndex" => {
                            if let Some(FbxProp::I32Array(arr)) = sub.props.first() {
                                g.color_indices = arr.clone();
                            }
                        }
                        "MappingInformationType" => {
                            if let Some(s) = sub.props.first().and_then(FbxProp::as_str) {
                                g.color_mapping = s.to_owned();
                            }
                        }
                        "ReferenceInformationType" => {
                            if let Some(s) = sub.props.first().and_then(FbxProp::as_str) {
                                g.color_ref = s.to_owned();
                            }
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    g
}

fn extract_bin_model(node: &BinNode) -> FbxModel {
    let mut m = FbxModel::default();
    for child in &node.children {
        if child.name == "Properties70" {
            for p in &child.children {
                if p.name == "P" && p.props.len() >= 7 {
                    let key = p.props[0].as_str().unwrap_or("");
                    let x = p.props[4].as_f64().unwrap_or(0.0) as f32;
                    let y = p.props[5].as_f64().unwrap_or(0.0) as f32;
                    let z = p.props[6].as_f64().unwrap_or(0.0) as f32;
                    match key {
                        "Lcl Translation" => m.translation = Vec3::new(x, y, z),
                        "Lcl Rotation" => m.rotation_deg = Vec3::new(x, y, z),
                        "Lcl Scaling" => m.scaling = Vec3::new(x, y, z),
                        _ => {}
                    }
                }
            }
        }
    }
    m
}

fn extract_bin_material(node: &BinNode) -> [f32; 3] {
    for child in &node.children {
        if child.name == "Properties70" {
            for p in &child.children {
                if p.name == "P" && p.props.len() >= 7 {
                    let key = p.props[0].as_str().unwrap_or("");
                    if matches!(key, "DiffuseColor" | "Diffuse" | "BaseColor") {
                        let r = p.props[4].as_f64().unwrap_or(0.76) as f32;
                        let g = p.props[5].as_f64().unwrap_or(0.79) as f32;
                        let b = p.props[6].as_f64().unwrap_or(0.84) as f32;
                        return [r.clamp(0.0, 1.0), g.clamp(0.0, 1.0), b.clamp(0.0, 1.0)];
                    }
                }
            }
        }
    }
    DEFAULT_BASE_COLOR
}

// ============================================================================
// ASCII FBX
// ============================================================================

fn parse_ascii_fbx(bytes: &[u8]) -> Result<Model3dScene, String> {
    let text = String::from_utf8_lossy(bytes);
    if !text.contains("FBX") && !text.contains("Vertices:") {
        return Err("not a valid binary or ASCII FBX file".to_owned());
    }

    let mut geometries: HashMap<i64, FbxGeometry> = HashMap::new();
    let mut geom_order: Vec<i64> = Vec::new();
    let mut models: HashMap<i64, FbxModel> = HashMap::new();
    let mut materials: HashMap<i64, [f32; 3]> = HashMap::new();
    let mut connections: Vec<(i64, i64)> = Vec::new();

    let lines: Vec<&str> = text.lines().collect();
    let mut i = 0usize;
    let mut next_synthetic_id = 1i64;

    while i < lines.len() {
        let line = lines[i].trim();
        if line.starts_with(';') || line.is_empty() {
            i += 1;
            continue;
        }
        if line.starts_with("Geometry:") || (line.starts_with("Model:") && line.contains("\"Mesh\""))
        {
            let id = extract_ascii_id(line).unwrap_or_else(|| {
                let s = next_synthetic_id;
                next_synthetic_id += 1;
                s
            });
            let (block, next_i) = collect_brace_block(&lines, i);
            i = next_i;
            let geom = parse_ascii_geometry_block(&block);
            if !geom.vertices.is_empty() {
                geom_order.push(id);
                geometries.insert(id, geom);
            }
            if line.starts_with("Model:") {
                models.insert(id, parse_ascii_model_block(&block));
            }
            continue;
        }
        if line.starts_with("Model:") {
            let id = extract_ascii_id(line).unwrap_or(0);
            let (block, next_i) = collect_brace_block(&lines, i);
            i = next_i;
            if id != 0 {
                models.insert(id, parse_ascii_model_block(&block));
            }
            continue;
        }
        if line.starts_with("Material:") {
            let id = extract_ascii_id(line).unwrap_or(0);
            let (block, next_i) = collect_brace_block(&lines, i);
            i = next_i;
            if id != 0 {
                materials.insert(id, parse_ascii_material_block(&block));
            }
            continue;
        }
        if line.starts_with("C:") {
            let parts: Vec<&str> = line["C:".len()..].split(',').collect();
            if parts.len() >= 3 {
                if let (Ok(c), Ok(p)) = (parts[1].trim().parse::<i64>(), parts[2].trim().parse::<i64>())
                {
                    connections.push((c, p));
                }
            }
        }
        i += 1;
    }

    assemble_fbx_scene(&geometries, &geom_order, &models, &materials, &connections)
}

fn extract_ascii_id(header_line: &str) -> Option<i64> {
    let after_colon = header_line.split_once(':')?.1;
    after_colon.split(',').next()?.trim().parse::<i64>().ok()
}

fn collect_brace_block(lines: &[&str], start: usize) -> (String, usize) {
    let mut depth = 0i32;
    let mut seen_open = false;
    let mut out = String::new();
    let mut i = start;
    while i < lines.len() {
        let line = lines[i];
        out.push_str(line);
        out.push('\n');
        for ch in line.chars() {
            if ch == '{' {
                depth += 1;
                seen_open = true;
            } else if ch == '}' {
                depth -= 1;
            }
        }
        i += 1;
        if seen_open && depth <= 0 {
            break;
        }
    }
    (out, i)
}

fn parse_ascii_geometry_block(block: &str) -> FbxGeometry {
    let mut g = FbxGeometry::default();
    if let Some(nums) = extract_ascii_array(block, "Vertices:") {
        g.vertices = nums;
    }
    if let Some(nums) = extract_ascii_array(block, "PolygonVertexIndex:") {
        g.polygon_indices = nums.into_iter().map(|v| v as i32).collect();
    }
    if let Some(nums) = extract_ascii_array(block, "Normals:") {
        g.normals = nums;
        g.normal_mapping = "ByPolygonVertex".to_owned();
        g.normal_ref = "Direct".to_owned();
    }
    g
}

fn extract_ascii_array(block: &str, key: &str) -> Option<Vec<f64>> {
    let idx = block.find(key)?;
    let rest = &block[idx + key.len()..];
    // 兼容 `Vertices: *24 { a: 1,2,3 }` 以及旧版 ASCII `Vertices: 1,2,3`
    let after_a = if let Some(brace) = rest.find('{') {
        let sub = &rest[brace + 1..];
        let close = sub.find('}')?;
        let inner = &sub[..close];
        if let Some(a_idx) = inner.find("a:") {
            &inner[a_idx + 2..]
        } else {
            inner
        }
    } else {
        rest.lines().next()?
    };
    let vals: Vec<f64> = after_a
        .split(|c: char| c == ',' || c.is_whitespace())
        .filter(|t| !t.is_empty())
        .filter_map(|t| t.parse::<f64>().ok())
        .collect();
    (!vals.is_empty()).then_some(vals)
}

fn parse_ascii_model_block(block: &str) -> FbxModel {
    let mut m = FbxModel::default();
    for line in block.lines() {
        let t = line.trim();
        if let Some(rest) = t.strip_prefix("P:") {
            let parts: Vec<&str> = rest.split(',').collect();
            if parts.len() >= 7 {
                let key = parts[0].trim().trim_matches('"');
                let x = parts[4].trim().parse::<f32>().unwrap_or(0.0);
                let y = parts[5].trim().parse::<f32>().unwrap_or(0.0);
                let z = parts[6].trim().parse::<f32>().unwrap_or(0.0);
                match key {
                    "Lcl Translation" => m.translation = Vec3::new(x, y, z),
                    "Lcl Rotation" => m.rotation_deg = Vec3::new(x, y, z),
                    "Lcl Scaling" => m.scaling = Vec3::new(x, y, z),
                    _ => {}
                }
            }
        }
    }
    m
}

fn parse_ascii_material_block(block: &str) -> [f32; 3] {
    for line in block.lines() {
        let t = line.trim();
        if let Some(rest) = t.strip_prefix("P:") {
            let parts: Vec<&str> = rest.split(',').collect();
            if parts.len() >= 7 {
                let key = parts[0].trim().trim_matches('"');
                if matches!(key, "DiffuseColor" | "Diffuse" | "BaseColor") {
                    let r = parts[4].trim().parse::<f32>().unwrap_or(0.76);
                    let g = parts[5].trim().parse::<f32>().unwrap_or(0.79);
                    let b = parts[6].trim().parse::<f32>().unwrap_or(0.84);
                    return [r.clamp(0.0, 1.0), g.clamp(0.0, 1.0), b.clamp(0.0, 1.0)];
                }
            }
        }
    }
    DEFAULT_BASE_COLOR
}

// ============================================================================
// Common FBX Scene Assembly
// ============================================================================

fn assemble_fbx_scene(
    geometries: &HashMap<i64, FbxGeometry>,
    geom_order: &[i64],
    models: &HashMap<i64, FbxModel>,
    materials: &HashMap<i64, [f32; 3]>,
    connections: &[(i64, i64)],
) -> Result<Model3dScene, String> {
    if geometries.is_empty() {
        return Err("FBX file contains no mesh geometry".to_owned());
    }

    // 构建父子关系：geom -> model、model -> parent_model、material -> model
    let mut geom_to_models: HashMap<i64, Vec<i64>> = HashMap::new();
    let mut model_parent: HashMap<i64, i64> = HashMap::new();
    let mut model_color: HashMap<i64, [f32; 3]> = HashMap::new();

    for &(child, parent) in connections {
        if geometries.contains_key(&child) && models.contains_key(&parent) {
            geom_to_models.entry(child).or_default().push(parent);
        } else if models.contains_key(&child) && models.contains_key(&parent) {
            model_parent.insert(child, parent);
        } else if let Some(&col) = materials.get(&child) {
            if models.contains_key(&parent) {
                model_color.entry(parent).or_insert(col);
            }
        }
    }

    let world_matrix_of = |mut id: i64| -> Mat4 {
        let mut chain = Vec::new();
        let mut guard = 0;
        while let Some(m) = models.get(&id) {
            chain.push(m.local_matrix());
            guard += 1;
            if guard > 32 {
                break;
            }
            match model_parent.get(&id) {
                Some(&p) if p != 0 && p != id => id = p,
                _ => break,
            }
        }
        let mut world = Mat4::IDENTITY;
        for m in chain.into_iter().rev() {
            world *= m;
        }
        world
    };

    let mut builder = SceneBuilder::new(Model3dFormat::Fbx);
    builder.materials = materials.len();

    for &geom_id in geom_order {
        let Some(geom) = geometries.get(&geom_id) else {
            continue;
        };
        let instances = geom_to_models.get(&geom_id).cloned().unwrap_or_default();
        if instances.is_empty() {
            let world = if models.contains_key(&geom_id) {
                world_matrix_of(geom_id)
            } else {
                Mat4::IDENTITY
            };
            let color = model_color
                .get(&geom_id)
                .copied()
                .unwrap_or(DEFAULT_BASE_COLOR);
            append_fbx_geometry(geom, world, color, &mut builder)?;
        } else {
            for model_id in instances {
                let world = world_matrix_of(model_id);
                let color = model_color
                    .get(&model_id)
                    .copied()
                    .unwrap_or(DEFAULT_BASE_COLOR);
                append_fbx_geometry(geom, world, color, &mut builder)?;
            }
        }
    }

    builder.finish()
}

fn append_fbx_geometry(
    geom: &FbxGeometry,
    world: Mat4,
    mat_color: [f32; 3],
    builder: &mut SceneBuilder,
) -> Result<(), String> {
    let vert_count = geom.vertices.len() / 3;
    if vert_count == 0 {
        return Ok(());
    }
    builder.meshes += 1;

    let normal_mat = {
        let m3 = Mat3::from_mat4(world);
        if m3.determinant().abs() > 1e-8 {
            m3.inverse().transpose()
        } else {
            Mat3::IDENTITY
        }
    };

    let sample_normal = |pv_idx: usize, v_idx: usize| -> Option<Vec3> {
        if geom.normals.len() < 3 {
            return None;
        }
        let lookup = match geom.normal_mapping.as_str() {
            "ByVertice" => v_idx,
            _ => pv_idx,
        };
        let direct_idx = if geom.normal_ref == "IndexToDirect" {
            *geom.normal_indices.get(lookup)? as usize
        } else {
            lookup
        };
        let base = direct_idx.checked_mul(3)?;
        if base + 2 >= geom.normals.len() {
            return None;
        }
        let n = Vec3::new(
            geom.normals[base] as f32,
            geom.normals[base + 1] as f32,
            geom.normals[base + 2] as f32,
        );
        Some((normal_mat * n).normalize_or_zero())
    };

    let sample_color = |pv_idx: usize, v_idx: usize| -> [f32; 3] {
        if geom.colors.len() < 4 {
            return mat_color;
        }
        let lookup = match geom.color_mapping.as_str() {
            "ByVertice" => v_idx,
            _ => pv_idx,
        };
        let direct_idx = if geom.color_ref == "IndexToDirect" {
            match geom.color_indices.get(lookup) {
                Some(&i) if i >= 0 => i as usize,
                _ => return mat_color,
            }
        } else {
            lookup
        };
        let base = direct_idx * 4;
        if base + 2 >= geom.colors.len() {
            return mat_color;
        }
        [
            (geom.colors[base] as f32).clamp(0.0, 1.0),
            (geom.colors[base + 1] as f32).clamp(0.0, 1.0),
            (geom.colors[base + 2] as f32).clamp(0.0, 1.0),
        ]
    };

    if geom.polygon_indices.is_empty() {
        for v_idx in 0..vert_count {
            let p = world.transform_point3(Vec3::new(
                geom.vertices[v_idx * 3] as f32,
                geom.vertices[v_idx * 3 + 1] as f32,
                geom.vertices[v_idx * 3 + 2] as f32,
            ));
            builder.push_vertex(p, sample_normal(v_idx, v_idx), sample_color(v_idx, v_idx), [0.0, 0.0])?;
        }
        return Ok(());
    }

    // PolygonVertexIndex 中负数按位取反（~idx）表示当前多边形的最后一个顶点
    let mut poly: Vec<u32> = Vec::with_capacity(8);
    for (pv_idx, &raw_idx) in geom.polygon_indices.iter().enumerate() {
        let is_end = raw_idx < 0;
        let v_idx = if is_end { (!raw_idx) as usize } else { raw_idx as usize };
        if v_idx < vert_count {
            let p = world.transform_point3(Vec3::new(
                geom.vertices[v_idx * 3] as f32,
                geom.vertices[v_idx * 3 + 1] as f32,
                geom.vertices[v_idx * 3 + 2] as f32,
            ));
            let n = sample_normal(pv_idx, v_idx);
            let c = sample_color(pv_idx, v_idx);
            let out_idx = builder.push_vertex(p, n, c, [0.0, 0.0])?;
            poly.push(out_idx);
        }
        if is_end {
            if poly.len() >= 3 {
                let v0 = poly[0];
                for i in 1..poly.len() - 1 {
                    builder.push_triangle(v0, poly[i], poly[i + 1], NO_TEXTURE)?;
                }
            }
            poly.clear();
        }
    }

    Ok(())
}
