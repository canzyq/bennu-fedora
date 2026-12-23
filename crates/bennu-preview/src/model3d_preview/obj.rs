//! Wavefront OBJ（含可选 `.mtl` 材质与漫反射贴图）解析器。
//! 支持顶点色、法线、UV、负相对索引与任意多边形扇形三角化。

use std::collections::HashMap;
use std::path::Path;

use glam::Vec3;

use super::{
    read_sibling_asset, Model3dFormat, Model3dScene, ModelTexture, SceneBuilder,
    DEFAULT_BASE_COLOR, NO_TEXTURE,
};

struct ObjMaterial {
    kd: [f32; 3],
    texture_id: u16,
}

pub(crate) fn parse_obj(path: &Path, bytes: &[u8]) -> Result<Model3dScene, String> {
    let text = String::from_utf8_lossy(bytes);
    let mut raw_positions: Vec<Vec3> = Vec::new();
    let mut raw_colors: Vec<Option<[f32; 3]>> = Vec::new();
    let mut raw_normals: Vec<Vec3> = Vec::new();
    let mut raw_uvs: Vec<[f32; 2]> = Vec::new();

    let mut builder = SceneBuilder::new(Model3dFormat::Obj);
    let mut materials: HashMap<String, ObjMaterial> = HashMap::new();
    let mut current_color = DEFAULT_BASE_COLOR;
    let mut current_tex = NO_TEXTURE;
    let mut vertex_cache: HashMap<(u32, i32, i32, u16, [u8; 3]), u32> = HashMap::new();
    let mut face_verts: Vec<u32> = Vec::with_capacity(8);

    for raw_line in text.lines() {
        let line = raw_line.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        let mut parts = line.split_whitespace();
        let Some(tag) = parts.next() else {
            continue;
        };
        match tag {
            "v" => {
                let Some(x) = parts.next().and_then(|s| s.parse::<f32>().ok()) else {
                    continue;
                };
                let Some(y) = parts.next().and_then(|s| s.parse::<f32>().ok()) else {
                    continue;
                };
                let Some(z) = parts.next().and_then(|s| s.parse::<f32>().ok()) else {
                    continue;
                };
                raw_positions.push(Vec3::new(x, y, z));
                // 支持非标准扩展 `v x y z r g b` 顶点色
                let vc = match (
                    parts.next().and_then(|s| s.parse::<f32>().ok()),
                    parts.next().and_then(|s| s.parse::<f32>().ok()),
                    parts.next().and_then(|s| s.parse::<f32>().ok()),
                ) {
                    (Some(r), Some(g), Some(b)) => {
                        let scale = if r > 1.0 || g > 1.0 || b > 1.0 {
                            1.0 / 255.0
                        } else {
                            1.0
                        };
                        Some([r * scale, g * scale, b * scale])
                    }
                    _ => None,
                };
                raw_colors.push(vc);
            }
            "vn" => {
                if let (Some(x), Some(y), Some(z)) = (
                    parts.next().and_then(|s| s.parse::<f32>().ok()),
                    parts.next().and_then(|s| s.parse::<f32>().ok()),
                    parts.next().and_then(|s| s.parse::<f32>().ok()),
                ) {
                    raw_normals.push(Vec3::new(x, y, z));
                }
            }
            "vt" => {
                if let (Some(u), Some(v)) = (
                    parts.next().and_then(|s| s.parse::<f32>().ok()),
                    parts.next().and_then(|s| s.parse::<f32>().ok()),
                ) {
                    // OBJ 的 V 轴原点在左下角，贴图采样原点在左上角
                    raw_uvs.push([u, 1.0 - v]);
                }
            }
            "o" | "g" => {
                builder.meshes += 1;
            }
            "mtllib" => {
                let mtl_name = line["mtllib".len()..].trim();
                if let Some(mtl_bytes) = read_sibling_asset(path, mtl_name) {
                    load_mtl(path, &mtl_bytes, &mut builder, &mut materials);
                }
            }
            "usemtl" => {
                let name = line["usemtl".len()..].trim();
                if let Some(mat) = materials.get(name) {
                    current_color = mat.kd;
                    current_tex = mat.texture_id;
                } else {
                    current_color = DEFAULT_BASE_COLOR;
                    current_tex = NO_TEXTURE;
                }
            }
            "f" => {
                face_verts.clear();
                for token in parts {
                    let mut segs = token.split('/');
                    let Some(v_idx) = segs
                        .next()
                        .and_then(|s| parse_obj_index(s, raw_positions.len()))
                    else {
                        continue;
                    };
                    let vt_idx = segs
                        .next()
                        .filter(|s| !s.is_empty())
                        .and_then(|s| parse_obj_index(s, raw_uvs.len()));
                    let vn_idx = segs
                        .next()
                        .filter(|s| !s.is_empty())
                        .and_then(|s| parse_obj_index(s, raw_normals.len()));

                    let col = raw_colors
                        .get(v_idx)
                        .copied()
                        .flatten()
                        .unwrap_or(current_color);
                    let col_key = [
                        (col[0].clamp(0.0, 1.0) * 255.0) as u8,
                        (col[1].clamp(0.0, 1.0) * 255.0) as u8,
                        (col[2].clamp(0.0, 1.0) * 255.0) as u8,
                    ];
                    let key = (
                        v_idx as u32,
                        vt_idx.map(|i| i as i32).unwrap_or(-1),
                        vn_idx.map(|i| i as i32).unwrap_or(-1),
                        current_tex,
                        col_key,
                    );
                    let out_idx = if let Some(&existing) = vertex_cache.get(&key) {
                        existing
                    } else {
                        let pos = raw_positions[v_idx];
                        let normal = vn_idx.map(|i| raw_normals[i]);
                        let uv = vt_idx.map(|i| raw_uvs[i]).unwrap_or([0.0, 0.0]);
                        let idx = builder.push_vertex(pos, normal, col, uv)?;
                        vertex_cache.insert(key, idx);
                        idx
                    };
                    face_verts.push(out_idx);
                }
                if face_verts.len() >= 3 {
                    let v0 = face_verts[0];
                    for i in 1..face_verts.len() - 1 {
                        builder.push_triangle(v0, face_verts[i], face_verts[i + 1], current_tex)?;
                    }
                }
            }
            _ => {}
        }
    }

    // 若 OBJ 仅含顶点没有面，按点云保留
    if builder.positions.is_empty() && !raw_positions.is_empty() {
        for (i, pos) in raw_positions.into_iter().enumerate() {
            let col = raw_colors.get(i).copied().flatten().unwrap_or(DEFAULT_BASE_COLOR);
            builder.push_vertex(pos, None, col, [0.0, 0.0])?;
        }
    }

    builder.materials = materials.len();
    builder.finish()
}

fn parse_obj_index(token: &str, len: usize) -> Option<usize> {
    let raw: isize = token.parse().ok()?;
    if raw > 0 {
        let idx = (raw - 1) as usize;
        (idx < len).then_some(idx)
    } else if raw < 0 {
        let back = (-raw) as usize;
        (back <= len).then(|| len - back)
    } else {
        None
    }
}

fn load_mtl(
    obj_path: &Path,
    bytes: &[u8],
    builder: &mut SceneBuilder,
    materials: &mut HashMap<String, ObjMaterial>,
) {
    let text = String::from_utf8_lossy(bytes);
    let mut active_name: Option<String> = None;

    for raw_line in text.lines() {
        let line = raw_line.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        let mut parts = line.split_whitespace();
        let Some(tag) = parts.next() else {
            continue;
        };
        match tag {
            "newmtl" => {
                let name = line["newmtl".len()..].trim().to_owned();
                if !name.is_empty() {
                    materials.entry(name.clone()).or_insert(ObjMaterial {
                        kd: DEFAULT_BASE_COLOR,
                        texture_id: NO_TEXTURE,
                    });
                    active_name = Some(name);
                }
            }
            "Kd" => {
                if let (Some(name), Some(r), Some(g), Some(b)) = (
                    active_name.as_deref(),
                    parts.next().and_then(|s| s.parse::<f32>().ok()),
                    parts.next().and_then(|s| s.parse::<f32>().ok()),
                    parts.next().and_then(|s| s.parse::<f32>().ok()),
                ) {
                    if let Some(mat) = materials.get_mut(name) {
                        mat.kd = [r.clamp(0.0, 1.0), g.clamp(0.0, 1.0), b.clamp(0.0, 1.0)];
                    }
                }
            }
            "map_Kd" => {
                if let Some(name) = active_name.as_deref() {
                    // 跳过选项参数（如 -s / -o），取最后一个词作贴图路径
                    if let Some(tex_rel) = line["map_Kd".len()..].split_whitespace().last() {
                        if let Some(img_bytes) = read_sibling_asset(obj_path, tex_rel) {
                            if let Some(texture) = ModelTexture::from_bytes(&img_bytes) {
                                let id = builder.add_texture(texture);
                                if let Some(mat) = materials.get_mut(name) {
                                    mat.texture_id = id;
                                }
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }
}
