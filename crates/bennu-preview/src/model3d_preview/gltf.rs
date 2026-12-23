//! glTF 2.0（`.gltf` JSON 与 `.glb` 二进制容器）解析器。
//! 支持节点层级变换、三角形/条带/扇形/点云图元、法线、顶点色、UV、PBR 基色与贴图。

use std::collections::HashMap;
use std::path::Path;

use bennu_localization::tr;
use base64::Engine as _;
use glam::{Mat3, Mat4, Quat, Vec3};
use serde::Deserialize;

use super::{
    read_sibling_asset, Model3dFormat, Model3dScene, ModelTexture, SceneBuilder,
    DEFAULT_BASE_COLOR, DEFAULT_METALLIC, DEFAULT_ROUGHNESS, NO_TEXTURE,
};

const GLB_MAGIC: u32 = 0x4654_6C67; // "glTF"
const CHUNK_JSON: u32 = 0x4E4F_534A; // "JSON"
const CHUNK_BIN: u32 = 0x004E_4942; // "BIN\0"

#[derive(Deserialize, Default)]
struct GltfRoot {
    #[serde(default, rename = "extensionsRequired")]
    extensions_required: Vec<String>,
    #[serde(default)]
    scene: Option<usize>,
    #[serde(default)]
    scenes: Vec<GltfScene>,
    #[serde(default)]
    nodes: Vec<GltfNode>,
    #[serde(default)]
    meshes: Vec<GltfMesh>,
    #[serde(default)]
    materials: Vec<GltfMaterial>,
    #[serde(default)]
    textures: Vec<GltfTexture>,
    #[serde(default)]
    images: Vec<GltfImage>,
    #[serde(default)]
    accessors: Vec<GltfAccessor>,
    #[serde(default, rename = "bufferViews")]
    buffer_views: Vec<GltfBufferView>,
    #[serde(default)]
    buffers: Vec<GltfBuffer>,
}

#[derive(Deserialize, Default)]
struct GltfScene {
    #[serde(default)]
    nodes: Vec<usize>,
}

#[derive(Deserialize, Default)]
struct GltfNode {
    #[serde(default)]
    mesh: Option<usize>,
    #[serde(default)]
    children: Vec<usize>,
    #[serde(default)]
    matrix: Option<[f32; 16]>,
    #[serde(default)]
    translation: Option<[f32; 3]>,
    #[serde(default)]
    rotation: Option<[f32; 4]>,
    #[serde(default)]
    scale: Option<[f32; 3]>,
}

impl GltfNode {
    fn local_matrix(&self) -> Mat4 {
        if let Some(m) = self.matrix {
            return Mat4::from_cols_array(&m);
        }
        let t = self.translation.map(Vec3::from_array).unwrap_or(Vec3::ZERO);
        let r = self
            .rotation
            .map(|q| {
                let raw = Quat::from_xyzw(q[0], q[1], q[2], q[3]);
                if raw.length_squared() > 1e-8 {
                    raw.normalize()
                } else {
                    Quat::IDENTITY
                }
            })
            .unwrap_or(Quat::IDENTITY);
        let s = self.scale.map(Vec3::from_array).unwrap_or(Vec3::ONE);
        Mat4::from_scale_rotation_translation(s, r, t)
    }
}

#[derive(Deserialize, Default)]
struct GltfMesh {
    #[serde(default)]
    primitives: Vec<GltfPrimitive>,
}

#[derive(Deserialize, Default)]
struct GltfPrimitive {
    #[serde(default)]
    attributes: HashMap<String, usize>,
    #[serde(default)]
    indices: Option<usize>,
    #[serde(default)]
    material: Option<usize>,
    #[serde(default = "default_tri_mode")]
    mode: u32,
    #[serde(default)]
    extensions: Option<HashMap<String, serde_json::Value>>,
}

fn default_tri_mode() -> u32 {
    4 // TRIANGLES
}

#[derive(Deserialize, Default)]
struct GltfMaterial {
    #[serde(default, rename = "pbrMetallicRoughness")]
    pbr: Option<GltfPbr>,
}

#[derive(Deserialize, Default)]
struct GltfPbr {
    #[serde(default, rename = "baseColorFactor")]
    base_color_factor: Option<[f32; 4]>,
    #[serde(default, rename = "baseColorTexture")]
    base_color_texture: Option<GltfTextureInfo>,
    #[serde(default, rename = "metallicRoughnessTexture")]
    metallic_roughness_texture: Option<GltfTextureInfo>,
    #[serde(default, rename = "metallicFactor")]
    metallic_factor: Option<f32>,
    #[serde(default, rename = "roughnessFactor")]
    roughness_factor: Option<f32>,
}

#[derive(Deserialize, Default)]
struct GltfTextureInfo {
    index: usize,
}

#[derive(Deserialize, Default)]
struct GltfTexture {
    source: Option<usize>,
}

#[derive(Deserialize, Default)]
struct GltfImage {
    uri: Option<String>,
    #[serde(rename = "bufferView")]
    buffer_view: Option<usize>,
}

#[derive(Deserialize)]
struct GltfAccessor {
    #[serde(rename = "bufferView")]
    buffer_view: Option<usize>,
    #[serde(default, rename = "byteOffset")]
    byte_offset: usize,
    #[serde(rename = "componentType")]
    component_type: u32,
    #[serde(default)]
    normalized: bool,
    count: usize,
    #[serde(rename = "type")]
    kind: String,
}

#[derive(Deserialize)]
struct GltfBufferView {
    buffer: usize,
    #[serde(default, rename = "byteOffset")]
    byte_offset: usize,
    #[serde(rename = "byteLength")]
    byte_length: usize,
    #[serde(default, rename = "byteStride")]
    byte_stride: Option<usize>,
}

#[derive(Deserialize, Default)]
struct GltfBuffer {
    uri: Option<String>,
}

pub(crate) fn parse_glb(path: &Path, bytes: &[u8]) -> Result<Model3dScene, String> {
    if bytes.len() < 12 {
        return Err("GLB header is truncated".to_owned());
    }
    let magic = u32::from_le_bytes(bytes[0..4].try_into().unwrap());
    let version = u32::from_le_bytes(bytes[4..8].try_into().unwrap());
    if magic != GLB_MAGIC {
        return Err("invalid GLB magic header".to_owned());
    }
    if version != 2 {
        return Err(format!("unsupported glTF version {version}"));
    }

    let mut offset = 12usize;
    let mut json_slice: Option<&[u8]> = None;
    let mut bin_slice: Option<&[u8]> = None;
    while offset + 8 <= bytes.len() {
        let chunk_len = u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap()) as usize;
        let chunk_type = u32::from_le_bytes(bytes[offset + 4..offset + 8].try_into().unwrap());
        offset += 8;
        if offset.checked_add(chunk_len).is_none_or(|end| end > bytes.len()) {
            return Err("GLB chunk extends past end of file".to_owned());
        }
        let data = &bytes[offset..offset + chunk_len];
        match chunk_type {
            CHUNK_JSON if json_slice.is_none() => json_slice = Some(data),
            CHUNK_BIN if bin_slice.is_none() => bin_slice = Some(data),
            _ => {}
        }
        offset += chunk_len;
    }

    let json_bytes = json_slice.ok_or_else(|| "GLB is missing JSON chunk".to_owned())?;
    let root: GltfRoot =
        serde_json::from_slice(json_bytes).map_err(|e| format!("invalid glTF JSON: {e}"))?;
    build_gltf_scene(path, Model3dFormat::Glb, &root, bin_slice)
}

pub(crate) fn parse_gltf(path: &Path, bytes: &[u8]) -> Result<Model3dScene, String> {
    let root: GltfRoot =
        serde_json::from_slice(bytes).map_err(|e| format!("invalid glTF JSON: {e}"))?;
    build_gltf_scene(path, Model3dFormat::Gltf, &root, None)
}

fn build_gltf_scene(
    path: &Path,
    format: Model3dFormat,
    root: &GltfRoot,
    embedded_bin: Option<&[u8]>,
) -> Result<Model3dScene, String> {
    let mut saw_draco = root
        .extensions_required
        .iter()
        .any(|e| e == "KHR_draco_mesh_compression");
    let mut saw_meshopt = root
        .extensions_required
        .iter()
        .any(|e| e == "EXT_meshopt_compression");
    if !saw_draco {
        saw_draco = root.meshes.iter().any(|m| {
            m.primitives.iter().any(|p| {
                p.extensions
                    .as_ref()
                    .is_some_and(|ex| ex.contains_key("KHR_draco_mesh_compression"))
            })
        });
    }
    if !saw_meshopt {
        saw_meshopt = root.meshes.iter().any(|m| {
            m.primitives.iter().any(|p| {
                p.extensions
                    .as_ref()
                    .is_some_and(|ex| ex.contains_key("EXT_meshopt_compression"))
            })
        });
    }

    // 1. 解析所有 buffer（内嵌 BIN、data URI 或同级外部 .bin）
    let mut buffers: Vec<Vec<u8>> = Vec::with_capacity(root.buffers.len());
    for (idx, buf) in root.buffers.iter().enumerate() {
        if let Some(uri) = &buf.uri {
            if let Some(decoded) = decode_data_uri(uri) {
                buffers.push(decoded);
            } else if let Some(external) = read_sibling_asset(path, uri) {
                buffers.push(external);
            } else {
                buffers.push(Vec::new());
            }
        } else if idx == 0 {
            buffers.push(embedded_bin.map(|b| b.to_vec()).unwrap_or_default());
        } else {
            buffers.push(Vec::new());
        }
    }

    let mut builder = SceneBuilder::new(format);
    builder.materials = root.materials.len();

    // 2. 预解材质基色、金属度/粗糙度与贴图
    let mut material_colors: Vec<[f32; 3]> = Vec::with_capacity(root.materials.len());
    let mut material_pbr: Vec<[f32; 2]> = Vec::with_capacity(root.materials.len());
    let mut material_textures: Vec<u16> = Vec::with_capacity(root.materials.len());
    let mut decoded_images: HashMap<usize, u16> = HashMap::new();

    for mat in &root.materials {
        let mut tex_id = NO_TEXTURE;
        if let Some(tex_info) = mat.pbr.as_ref().and_then(|p| p.base_color_texture.as_ref()) {
            if let Some(img_idx) = root.textures.get(tex_info.index).and_then(|t| t.source) {
                if let Some(&cached) = decoded_images.get(&img_idx) {
                    tex_id = cached;
                } else if let Some(img_bytes) = load_gltf_image(path, root, &buffers, img_idx) {
                    if let Some(texture) = ModelTexture::from_bytes(&img_bytes) {
                        tex_id = builder.add_texture(texture);
                    }
                    decoded_images.insert(img_idx, tex_id);
                }
            }
        }
        material_textures.push(tex_id);

        // 带 baseColorTexture 时，glTF 规范要求未指定的 baseColorFactor 默认为 [1, 1, 1]（不能压暗贴图）
        let default_col = if tex_id != NO_TEXTURE {
            [1.0, 1.0, 1.0]
        } else {
            DEFAULT_BASE_COLOR
        };
        let base_color = mat
            .pbr
            .as_ref()
            .and_then(|p| p.base_color_factor)
            .map(|c| [c[0], c[1], c[2]])
            .unwrap_or(default_col);
        material_colors.push(base_color);

        let mut metallic = mat
            .pbr
            .as_ref()
            .and_then(|p| p.metallic_factor)
            .unwrap_or(DEFAULT_METALLIC);
        let mut roughness = mat
            .pbr
            .as_ref()
            .and_then(|p| p.roughness_factor)
            .unwrap_or(DEFAULT_ROUGHNESS);

        // 若材质带 metallicRoughnessTexture（B=金属度, G=粗糙度），采样其均值调制因子，
        // 避免 Blender/Meshy 等导出器默认 metallicFactor=1.0 时把非金属模型误渲染成全镜面金属
        if let Some(mr_info) = mat
            .pbr
            .as_ref()
            .and_then(|p| p.metallic_roughness_texture.as_ref())
        {
            if let Some(img_idx) = root.textures.get(mr_info.index).and_then(|t| t.source) {
                if let Some(img_bytes) = load_gltf_image(path, root, &buffers, img_idx) {
                    if let Some((avg_m, avg_r)) = estimate_mr_texture_factors(&img_bytes) {
                        let m_fac = mat
                            .pbr
                            .as_ref()
                            .and_then(|p| p.metallic_factor)
                            .unwrap_or(1.0);
                        let r_fac = mat
                            .pbr
                            .as_ref()
                            .and_then(|p| p.roughness_factor)
                            .unwrap_or(1.0);
                        metallic = (m_fac * avg_m).clamp(0.0, 1.0);
                        roughness = (r_fac * avg_r).clamp(0.06, 1.0);
                    }
                }
            }
        }
        material_pbr.push([metallic, roughness]);
    }

    // 3. 按场景节点层级遍历（若未定义 scene/nodes 则回退直接遍历所有 meshes）
    let mut emitted_mesh = false;
    let scene_roots: Vec<usize> = if !root.scenes.is_empty() {
        let idx = root.scene.unwrap_or(0).min(root.scenes.len() - 1);
        root.scenes[idx].nodes.clone()
    } else if !root.nodes.is_empty() {
        (0..root.nodes.len()).collect()
    } else {
        Vec::new()
    };

    for root_node in scene_roots {
        visit_node(
            root,
            &buffers,
            &material_colors,
            &material_pbr,
            &material_textures,
            root_node,
            Mat4::IDENTITY,
            0,
            &mut builder,
            &mut emitted_mesh,
        )?;
    }

    if !emitted_mesh {
        for mesh_idx in 0..root.meshes.len() {
            append_mesh(
                root,
                &buffers,
                &material_colors,
                &material_pbr,
                &material_textures,
                mesh_idx,
                Mat4::IDENTITY,
                &mut builder,
            )?;
        }
    }

    if builder.positions.is_empty() {
        if saw_draco {
            return Err(tr!(
                "Draco-compressed glTF/GLB meshes (KHR_draco_mesh_compression) are not supported yet"
            ));
        }
        if saw_meshopt {
            return Err(tr!(
                "Meshopt-compressed glTF/GLB meshes (EXT_meshopt_compression) are not supported yet"
            ));
        }
    }

    builder.finish()
}

#[allow(clippy::too_many_arguments)]
fn visit_node(
    root: &GltfRoot,
    buffers: &[Vec<u8>],
    material_colors: &[[f32; 3]],
    material_pbr: &[[f32; 2]],
    material_textures: &[u16],
    node_idx: usize,
    parent_xform: Mat4,
    depth: usize,
    builder: &mut SceneBuilder,
    emitted_mesh: &mut bool,
) -> Result<(), String> {
    if depth > 64 {
        return Ok(());
    }
    let Some(node) = root.nodes.get(node_idx) else {
        return Ok(());
    };
    let world = parent_xform * node.local_matrix();
    if let Some(mesh_idx) = node.mesh {
        append_mesh(
            root,
            buffers,
            material_colors,
            material_pbr,
            material_textures,
            mesh_idx,
            world,
            builder,
        )?;
        *emitted_mesh = true;
    }
    for &child in &node.children {
        visit_node(
            root,
            buffers,
            material_colors,
            material_pbr,
            material_textures,
            child,
            world,
            depth + 1,
            builder,
            emitted_mesh,
        )?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn append_mesh(
    root: &GltfRoot,
    buffers: &[Vec<u8>],
    material_colors: &[[f32; 3]],
    material_pbr: &[[f32; 2]],
    material_textures: &[u16],
    mesh_idx: usize,
    world: Mat4,
    builder: &mut SceneBuilder,
) -> Result<(), String> {
    let Some(mesh) = root.meshes.get(mesh_idx) else {
        return Ok(());
    };
    builder.meshes += 1;

    let normal_mat = {
        let m3 = Mat3::from_mat4(world);
        if m3.determinant().abs() > 1e-8 {
            m3.inverse().transpose()
        } else {
            Mat3::IDENTITY
        }
    };

    for prim in &mesh.primitives {
        let Some(&pos_acc) = prim.attributes.get("POSITION") else {
            continue;
        };
        // 若某个图元用了 Draco/稀疏缓冲等无 bufferView 的结构，跳过该图元并在汇总时给出清晰提示
        let Ok(positions) = read_vec3_accessor(root, buffers, pos_acc) else {
            continue;
        };
        if positions.is_empty() {
            continue;
        }
        let normals = prim
            .attributes
            .get("NORMAL")
            .and_then(|&idx| read_vec3_accessor(root, buffers, idx).ok());
        let uvs = prim
            .attributes
            .get("TEXCOORD_0")
            .and_then(|&idx| read_vec2_accessor(root, buffers, idx).ok());
        let vcolors = prim
            .attributes
            .get("COLOR_0")
            .and_then(|&idx| read_color_accessor(root, buffers, idx).ok());

        let mat_color = prim
            .material
            .and_then(|m| material_colors.get(m).copied())
            .unwrap_or(DEFAULT_BASE_COLOR);
        let [metallic, roughness] = prim
            .material
            .and_then(|m| material_pbr.get(m).copied())
            .unwrap_or([DEFAULT_METALLIC, DEFAULT_ROUGHNESS]);
        let tex_id = prim
            .material
            .and_then(|m| material_textures.get(m).copied())
            .unwrap_or(NO_TEXTURE);

        let base_vertex = builder.positions.len() as u32;
        for (i, pos) in positions.iter().enumerate() {
            let wp = world.transform_point3(*pos);
            let wn = normals
                .as_ref()
                .and_then(|ns| ns.get(i))
                .map(|n| (normal_mat * *n).normalize_or_zero());
            let col = vcolors
                .as_ref()
                .and_then(|cs| cs.get(i))
                .map(|vc| [vc[0] * mat_color[0], vc[1] * mat_color[1], vc[2] * mat_color[2]])
                .unwrap_or(mat_color);
            let uv = uvs.as_ref().and_then(|u| u.get(i).copied()).unwrap_or([0.0, 0.0]);
            builder.push_vertex_pbr(wp, wn, col, uv, metallic, roughness)?;
        }

        // mode 0 = POINTS（点云，不构建三角形）
        if prim.mode == 0 {
            continue;
        }

        let indices: Vec<u32> = if let Some(idx_acc) = prim.indices {
            match read_indices_accessor(root, buffers, idx_acc) {
                Ok(v) => v,
                Err(_) => continue,
            }
        } else {
            (0..positions.len() as u32).collect()
        };

        match prim.mode {
            4 => {
                // TRIANGLES
                for tri in indices.chunks_exact(3) {
                    builder.push_triangle(
                        base_vertex + tri[0],
                        base_vertex + tri[1],
                        base_vertex + tri[2],
                        tex_id,
                    )?;
                }
            }
            5 => {
                // TRIANGLE_STRIP
                for i in 0..indices.len().saturating_sub(2) {
                    let (a, b, c) = if i % 2 == 0 {
                        (indices[i], indices[i + 1], indices[i + 2])
                    } else {
                        (indices[i], indices[i + 2], indices[i + 1])
                    };
                    builder.push_triangle(base_vertex + a, base_vertex + b, base_vertex + c, tex_id)?;
                }
            }
            6 => {
                // TRIANGLE_FAN
                if indices.len() >= 3 {
                    let first = indices[0];
                    for i in 1..indices.len() - 1 {
                        builder.push_triangle(
                            base_vertex + first,
                            base_vertex + indices[i],
                            base_vertex + indices[i + 1],
                            tex_id,
                        )?;
                    }
                }
            }
            _ => {}
        }
    }
    Ok(())
}

fn estimate_mr_texture_factors(bytes: &[u8]) -> Option<(f32, f32)> {
    let decoded = ::image::load_from_memory(bytes).ok()?;
    let small = decoded.resize(32, 32, ::image::imageops::FilterType::Triangle).to_rgb8();
    let count = (small.width() * small.height()) as f64;
    if count <= 0.0 {
        return None;
    }
    let mut sum_g = 0.0_f64;
    let mut sum_b = 0.0_f64;
    for px in small.pixels() {
        sum_g += px[1] as f64 / 255.0;
        sum_b += px[2] as f64 / 255.0;
    }
    Some(((sum_b / count) as f32, (sum_g / count) as f32))
}

fn load_gltf_image(
    path: &Path,
    root: &GltfRoot,
    buffers: &[Vec<u8>],
    img_idx: usize,
) -> Option<Vec<u8>> {
    let img = root.images.get(img_idx)?;
    if let Some(bv_idx) = img.buffer_view {
        let bv = root.buffer_views.get(bv_idx)?;
        let buf = buffers.get(bv.buffer)?;
        let end = bv.byte_offset.checked_add(bv.byte_length)?;
        return buf.get(bv.byte_offset..end).map(|s| s.to_vec());
    }
    if let Some(uri) = &img.uri {
        if let Some(decoded) = decode_data_uri(uri) {
            return Some(decoded);
        }
        return read_sibling_asset(path, uri);
    }
    None
}

fn decode_data_uri(uri: &str) -> Option<Vec<u8>> {
    let rest = uri.strip_prefix("data:")?;
    let (meta, payload) = rest.split_once(',')?;
    if meta.ends_with(";base64") {
        base64::engine::general_purpose::STANDARD
            .decode(payload.trim())
            .ok()
    } else {
        None
    }
}

fn accessor_slice<'a>(
    root: &GltfRoot,
    buffers: &'a [Vec<u8>],
    acc_idx: usize,
    expected_components: usize,
) -> Result<(&'a [u8], usize, usize, u32, bool), String> {
    let acc = root
        .accessors
        .get(acc_idx)
        .ok_or_else(|| "invalid glTF accessor index".to_owned())?;
    let bv_idx = acc
        .buffer_view
        .ok_or_else(|| "sparse-only glTF accessor is not supported".to_owned())?;
    let bv = root
        .buffer_views
        .get(bv_idx)
        .ok_or_else(|| "invalid glTF bufferView index".to_owned())?;
    let buf = buffers
        .get(bv.buffer)
        .ok_or_else(|| "missing glTF buffer".to_owned())?;
    let comp_size = component_byte_size(acc.component_type)
        .ok_or_else(|| format!("unsupported componentType {}", acc.component_type))?;
    let elem_size = comp_size * expected_components;
    let stride = bv.byte_stride.unwrap_or(elem_size).max(elem_size);
    let start = bv
        .byte_offset
        .checked_add(acc.byte_offset)
        .ok_or_else(|| "accessor offset overflow".to_owned())?;
    let needed = if acc.count == 0 {
        0
    } else {
        (acc.count - 1)
            .checked_mul(stride)
            .and_then(|s| s.checked_add(elem_size))
            .ok_or_else(|| "accessor byte span overflow".to_owned())?
    };
    let end = start
        .checked_add(needed)
        .ok_or_else(|| "accessor end overflow".to_owned())?;
    if end > buf.len() {
        return Err("glTF accessor out of buffer bounds".to_owned());
    }
    Ok((
        &buf[start..end],
        acc.count,
        stride,
        acc.component_type,
        acc.normalized,
    ))
}

fn component_byte_size(ct: u32) -> Option<usize> {
    match ct {
        5120 | 5121 => Some(1),
        5122 | 5123 => Some(2),
        5125 | 5126 => Some(4),
        _ => None,
    }
}

fn read_component_f32(slice: &[u8], ct: u32, normalized: bool) -> f32 {
    match ct {
        5126 => f32::from_le_bytes(slice[0..4].try_into().unwrap()),
        5121 => {
            let v = slice[0] as f32;
            if normalized { v / 255.0 } else { v }
        }
        5120 => {
            let v = (slice[0] as i8) as f32;
            if normalized { (v / 127.0).max(-1.0) } else { v }
        }
        5123 => {
            let v = u16::from_le_bytes(slice[0..2].try_into().unwrap()) as f32;
            if normalized { v / 65535.0 } else { v }
        }
        5122 => {
            let v = i16::from_le_bytes(slice[0..2].try_into().unwrap()) as f32;
            if normalized { (v / 32767.0).max(-1.0) } else { v }
        }
        5125 => u32::from_le_bytes(slice[0..4].try_into().unwrap()) as f32,
        _ => 0.0,
    }
}

fn read_vec3_accessor(root: &GltfRoot, buffers: &[Vec<u8>], idx: usize) -> Result<Vec<Vec3>, String> {
    let (data, count, stride, ct, norm) = accessor_slice(root, buffers, idx, 3)?;
    let cs = component_byte_size(ct).unwrap();
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        let base = i * stride;
        out.push(Vec3::new(
            read_component_f32(&data[base..], ct, norm),
            read_component_f32(&data[base + cs..], ct, norm),
            read_component_f32(&data[base + cs * 2..], ct, norm),
        ));
    }
    Ok(out)
}

fn read_vec2_accessor(
    root: &GltfRoot,
    buffers: &[Vec<u8>],
    idx: usize,
) -> Result<Vec<[f32; 2]>, String> {
    let (data, count, stride, ct, norm) = accessor_slice(root, buffers, idx, 2)?;
    let cs = component_byte_size(ct).unwrap();
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        let base = i * stride;
        out.push([
            read_component_f32(&data[base..], ct, norm),
            read_component_f32(&data[base + cs..], ct, norm),
        ]);
    }
    Ok(out)
}

fn read_color_accessor(
    root: &GltfRoot,
    buffers: &[Vec<u8>],
    idx: usize,
) -> Result<Vec<[f32; 3]>, String> {
    let acc = root
        .accessors
        .get(idx)
        .ok_or_else(|| "invalid color accessor".to_owned())?;
    let comps = match acc.kind.as_str() {
        "VEC3" => 3,
        "VEC4" => 4,
        _ => return Err("unsupported COLOR_0 type".to_owned()),
    };
    let (data, count, stride, ct, norm) = accessor_slice(root, buffers, idx, comps)?;
    let cs = component_byte_size(ct).unwrap();
    // 整型 COLOR_0 在 glTF 里按 [0, 1] 归一化
    let treat_norm = norm || ct == 5121 || ct == 5123;
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        let base = i * stride;
        out.push([
            read_component_f32(&data[base..], ct, treat_norm),
            read_component_f32(&data[base + cs..], ct, treat_norm),
            read_component_f32(&data[base + cs * 2..], ct, treat_norm),
        ]);
    }
    Ok(out)
}

fn read_indices_accessor(
    root: &GltfRoot,
    buffers: &[Vec<u8>],
    idx: usize,
) -> Result<Vec<u32>, String> {
    let (data, count, stride, ct, _) = accessor_slice(root, buffers, idx, 1)?;
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        let base = i * stride;
        let val = match ct {
            5121 => data[base] as u32,
            5123 => u16::from_le_bytes(data[base..base + 2].try_into().unwrap()) as u32,
            5125 => u32::from_le_bytes(data[base..base + 4].try_into().unwrap()),
            _ => return Err(format!("unsupported index componentType {ct}")),
        };
        out.push(val);
    }
    Ok(out)
}
