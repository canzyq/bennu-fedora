//! tiny-skia 软件渲染器兜底光栅化（无硬件 GPU 时使用）。
//! 不做按步长抽条破坏外壳；对超大网格使用空间体素聚类简化，确保表面连续无条纹。

use std::collections::HashMap;

use glam::{Mat4, Vec3, Vec4};
use iced::widget::image;

use super::{Model3dCamera, Model3dRenderMode, Model3dScene, NO_TEXTURE};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RenderQuality {
    Interactive,
    Idle,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RenderTheme {
    Dark,
    Light,
}

struct Framebuffer {
    width: usize,
    height: usize,
    rgba: Vec<u8>,
    depth: Vec<f32>,
}

impl Framebuffer {
    fn new(width: usize, height: usize, theme: RenderTheme) -> Self {
        let len = width * height;
        let mut rgba = vec![0u8; len * 4];
        let (top, bottom) = match theme {
            RenderTheme::Dark => ([34.0f32, 39.0, 48.0], [18.0f32, 21.0, 27.0]),
            RenderTheme::Light => ([242.0f32, 245.0, 250.0], [218.0f32, 224.0, 234.0]),
        };
        let inv_h = 1.0 / (height.max(1) as f32);
        for y in 0..height {
            let t = y as f32 * inv_h;
            let r = (top[0] + (bottom[0] - top[0]) * t) as u8;
            let g = (top[1] + (bottom[1] - top[1]) * t) as u8;
            let b = (top[2] + (bottom[2] - top[2]) * t) as u8;
            let row = y * width * 4;
            for x in 0..width {
                let p = row + x * 4;
                rgba[p] = r;
                rgba[p + 1] = g;
                rgba[p + 2] = b;
                rgba[p + 3] = 255;
            }
        }
        Self {
            width,
            height,
            rgba,
            depth: vec![f32::INFINITY; len],
        }
    }

    #[inline]
    fn put_pixel(&mut self, x: usize, y: usize, z: f32, r: u8, g: u8, b: u8) {
        let idx = y * self.width + x;
        if z < self.depth[idx] {
            self.depth[idx] = z;
            let p = idx * 4;
            self.rgba[p] = r;
            self.rgba[p + 1] = g;
            self.rgba[p + 2] = b;
            self.rgba[p + 3] = 255;
        }
    }

    #[inline]
    fn blend_pixel(&mut self, x: usize, y: usize, z: f32, r: u8, g: u8, b: u8, alpha: f32) {
        let idx = y * self.width + x;
        if z <= self.depth[idx] + 1e-4 {
            let p = idx * 4;
            let inv = 1.0 - alpha;
            self.rgba[p] = (self.rgba[p] as f32 * inv + r as f32 * alpha) as u8;
            self.rgba[p + 1] = (self.rgba[p + 1] as f32 * inv + g as f32 * alpha) as u8;
            self.rgba[p + 2] = (self.rgba[p + 2] as f32 * inv + b as f32 * alpha) as u8;
        }
    }
}

/// 将 3D 场景按当前相机软件光栅化为 `iced::widget::image::Handle`（用于 tiny-skia 兜底与单元测试）。
pub fn render_scene(
    scene: &Model3dScene,
    camera: &Model3dCamera,
    quality: RenderQuality,
    theme: RenderTheme,
) -> image::Handle {
    let (width, height) = match quality {
        RenderQuality::Interactive => (480usize, 360usize),
        RenderQuality::Idle => (840usize, 630usize),
    };
    let mut fb = Framebuffer::new(width, height, theme);

    let aspect = width as f32 / height as f32;
    let cos_pitch = camera.pitch.cos();
    let eye = Vec3::new(
        camera.distance * cos_pitch * camera.yaw.sin(),
        camera.distance * camera.pitch.sin(),
        camera.distance * cos_pitch * camera.yaw.cos(),
    );
    let target = Vec3::new(camera.pan.x, camera.pan.y, 0.0);
    let view = Mat4::look_at_rh(eye, target, Vec3::Y);
    let proj = Mat4::perspective_rh(40.0_f32.to_radians(), aspect, 0.05, 60.0);
    let vp = proj * view;

    if camera.show_grid {
        draw_ground_grid(&mut fb, &vp, scene.min_y, theme);
    }

    if scene.stats.is_point_cloud {
        render_point_cloud(&mut fb, scene, &vp, quality);
        return image::Handle::from_rgba(width as u32, height as u32, fb.rgba);
    }

    // 超大高模在软件模式下使用水密体素顶点聚类简化，保证表面完整绝不出现条纹
    if scene.stats.triangles > 300_000 {
        let grid_res = if quality == RenderQuality::Interactive {
            96.0
        } else {
            180.0
        };
        let (c_verts, c_tris) = voxel_cluster_mesh(scene, grid_res);
        rasterize_raw_mesh(
            &mut fb,
            &c_verts,
            &c_tris,
            &[],
            camera,
            theme,
            &vp,
            eye,
            target,
        );
        return image::Handle::from_rgba(width as u32, height as u32, fb.rgba);
    }

    let mut tris = Vec::with_capacity(scene.indices.len() / 3);
    for batch in &scene.batches {
        let start = batch.index_offset as usize;
        let end = start + batch.index_count as usize;
        for chunk in scene.indices[start..end].chunks_exact(3) {
            tris.push(([chunk[0], chunk[1], chunk[2]], batch.texture_id));
        }
    }
    rasterize_raw_mesh(
        &mut fb,
        &scene.vertices,
        &tris,
        &scene.textures,
        camera,
        theme,
        &vp,
        eye,
        target,
    );

    image::Handle::from_rgba(width as u32, height as u32, fb.rgba)
}

/// 空间体素顶点聚类：把同一体素格内的顶点合并到质心，自动折叠微小三角形，
/// 保持外壳连续、水密，完全消除按步长抽稀造成的条纹空洞。
fn voxel_cluster_mesh(
    scene: &Model3dScene,
    grid_res: f32,
) -> (Vec<super::GpuVertex>, Vec<([u32; 3], u16)>) {
    let mut cell_map: HashMap<(i32, i32, i32), u32> = HashMap::new();
    let mut accum_pos: Vec<Vec3> = Vec::new();
    let mut accum_norm: Vec<Vec3> = Vec::new();
    let mut accum_col: Vec<Vec3> = Vec::new();
    let mut accum_count: Vec<u32> = Vec::new();
    let mut vert_remap = vec![0u32; scene.vertices.len()];

    for (i, v) in scene.vertices.iter().enumerate() {
        let key = (
            (v.position[0] * grid_res).round() as i32,
            (v.position[1] * grid_res).round() as i32,
            (v.position[2] * grid_res).round() as i32,
        );
        let id = match cell_map.get(&key) {
            Some(&existing) => existing,
            None => {
                let next = accum_pos.len() as u32;
                cell_map.insert(key, next);
                accum_pos.push(Vec3::ZERO);
                accum_norm.push(Vec3::ZERO);
                accum_col.push(Vec3::ZERO);
                accum_count.push(0);
                next
            }
        };
        let u = id as usize;
        accum_pos[u] += Vec3::from_array(v.position);
        accum_norm[u] += Vec3::from_array(v.normal);
        accum_col[u] += Vec3::from_array(v.color);
        accum_count[u] += 1;
        vert_remap[i] = id;
    }

    let mut out_verts = Vec::with_capacity(accum_pos.len());
    for i in 0..accum_pos.len() {
        let inv = 1.0 / (accum_count[i].max(1) as f32);
        let p = accum_pos[i] * inv;
        let n = accum_norm[i].normalize_or_zero();
        let c = accum_col[i] * inv;
        out_verts.push(super::GpuVertex {
            position: p.to_array(),
            normal: if n.length_squared() > 1e-6 {
                n.to_array()
            } else {
                [0.0, 1.0, 0.0]
            },
            color: c.to_array(),
            uv: [0.0, 0.0],
            mat_params: [super::DEFAULT_METALLIC, super::DEFAULT_ROUGHNESS],
        });
    }

    let mut out_tris = Vec::new();
    for chunk in scene.indices.chunks_exact(3) {
        let a = vert_remap[chunk[0] as usize];
        let b = vert_remap[chunk[1] as usize];
        let c = vert_remap[chunk[2] as usize];
        if a != b && b != c && a != c {
            out_tris.push(([a, b, c], NO_TEXTURE));
        }
    }
    (out_verts, out_tris)
}

#[allow(clippy::too_many_arguments)]
fn rasterize_raw_mesh(
    fb: &mut Framebuffer,
    vertices: &[super::GpuVertex],
    tris: &[([u32; 3], u16)],
    textures: &[super::ModelTexture],
    camera: &Model3dCamera,
    theme: RenderTheme,
    vp: &Mat4,
    eye: Vec3,
    target: Vec3,
) {
    let width = fb.width;
    let height = fb.height;
    let w_f = width as f32;
    let h_f = height as f32;

    let cam_forward = (target - eye).normalize_or_zero();
    let cam_right = cam_forward.cross(Vec3::Y).normalize_or_zero();
    let cam_up = cam_right.cross(cam_forward).normalize_or_zero();
    let key_dir = (cam_right * 0.55 + cam_up * 0.72 - cam_forward * 0.42).normalize();
    let fill_dir = (-cam_right * 0.75 + cam_up * 0.25 - cam_forward * 0.40).normalize();
    let rim_dir = (cam_up * 0.50 + cam_forward * 0.85).normalize();

    let wire_color = match theme {
        RenderTheme::Dark => (185u8, 212u8, 255u8),
        RenderTheme::Light => (42u8, 66u8, 108u8),
    };
    let overlay_wire_color = (22u8, 28u8, 38u8);

    let mut projected = vec![Vec4::ZERO; vertices.len()];
    let mut valid_vert = vec![false; vertices.len()];
    for (i, v) in vertices.iter().enumerate() {
        let clip = *vp * Vec4::new(v.position[0], v.position[1], v.position[2], 1.0);
        if clip.w > 0.05 {
            let inv_w = 1.0 / clip.w;
            let sx = (clip.x * inv_w * 0.5 + 0.5) * w_f;
            let sy = (0.5 - clip.y * inv_w * 0.5) * h_f;
            let sz = clip.z * inv_w;
            projected[i] = Vec4::new(sx, sy, sz, inv_w);
            valid_vert[i] = (-1.0..=1.0).contains(&sz);
        }
    }

    for &([ia, ib, ic], tex_id) in tris {
        let (ia, ib, ic) = (ia as usize, ib as usize, ic as usize);
        if !(valid_vert[ia] && valid_vert[ib] && valid_vert[ic]) {
            continue;
        }
        let sa = projected[ia];
        let sb = projected[ib];
        let sc = projected[ic];

        let min_x = sa.x.min(sb.x).min(sc.x);
        let max_x = sa.x.max(sb.x).max(sc.x);
        let min_y = sa.y.min(sb.y).min(sc.y);
        let max_y = sa.y.max(sb.y).max(sc.y);
        if max_x < 0.0 || min_x >= w_f || max_y < 0.0 || min_y >= h_f {
            continue;
        }

        if camera.render_mode == Model3dRenderMode::Wireframe {
            draw_line_depth(fb, sa, sb, wire_color, 1.0);
            draw_line_depth(fb, sb, sc, wire_color, 1.0);
            draw_line_depth(fb, sc, sa, wire_color, 1.0);
            continue;
        }

        let area = edge_fn(sa.x, sa.y, sb.x, sb.y, sc.x, sc.y);
        if area.abs() < 0.05 {
            continue;
        }
        let inv_area = 1.0 / area;

        let x0 = (min_x.floor() as isize).max(0) as usize;
        let x1 = (max_x.ceil() as isize).min(width as isize - 1) as usize;
        let y0 = (min_y.floor() as isize).max(0) as usize;
        let y1 = (max_y.ceil() as isize).min(height as isize - 1) as usize;
        if x0 > x1 || y0 > y1 {
            continue;
        }

        let va = &vertices[ia];
        let vb = &vertices[ib];
        let vc = &vertices[ic];
        let pa = Vec3::from_array(va.position);
        let pb = Vec3::from_array(vb.position);
        let pc = Vec3::from_array(vc.position);

        let view_dir = (eye - pa).normalize_or_zero();
        let face_n = (pb - pa).cross(pc - pa);
        let flip = if face_n.dot(view_dir) < 0.0 { -1.0 } else { 1.0 };

        let na = Vec3::from_array(va.normal) * flip;
        let nb = Vec3::from_array(vb.normal) * flip;
        let nc = Vec3::from_array(vc.normal) * flip;

        let tex = if camera.render_mode != Model3dRenderMode::Normals && tex_id != NO_TEXTURE {
            textures.get(tex_id as usize)
        } else {
            None
        };

        let (ca, cb, cc) = match camera.render_mode {
            Model3dRenderMode::Normals => (normal_to_rgb(na), normal_to_rgb(nb), normal_to_rgb(nc)),
            Model3dRenderMode::Shaded | Model3dRenderMode::ShadedWireframe => {
                if tex.is_some() {
                    (
                        shade_vertex([1.0, 1.0, 1.0], na, view_dir, key_dir, fill_dir, rim_dir),
                        shade_vertex([1.0, 1.0, 1.0], nb, view_dir, key_dir, fill_dir, rim_dir),
                        shade_vertex([1.0, 1.0, 1.0], nc, view_dir, key_dir, fill_dir, rim_dir),
                    )
                } else {
                    (
                        shade_vertex(va.color, na, view_dir, key_dir, fill_dir, rim_dir),
                        shade_vertex(vb.color, nb, view_dir, key_dir, fill_dir, rim_dir),
                        shade_vertex(vc.color, nc, view_dir, key_dir, fill_dir, rim_dir),
                    )
                }
            }
            Model3dRenderMode::Wireframe => unreachable!(),
        };

        for y in y0..=y1 {
            let py = y as f32 + 0.5;
            for x in x0..=x1 {
                let px = x as f32 + 0.5;
                let w0 = edge_fn(sb.x, sb.y, sc.x, sc.y, px, py) * inv_area;
                let w1 = edge_fn(sc.x, sc.y, sa.x, sa.y, px, py) * inv_area;
                let w2 = 1.0 - w0 - w1;
                if w0 < -1e-4 || w1 < -1e-4 || w2 < -1e-4 {
                    continue;
                }
                let z = w0 * sa.z + w1 * sb.z + w2 * sc.z;
                let idx = y * width + x;
                if z >= fb.depth[idx] {
                    continue;
                }

                let mut r = w0 * ca[0] + w1 * cb[0] + w2 * cc[0];
                let mut g = w0 * ca[1] + w1 * cb[1] + w2 * cc[1];
                let mut b = w0 * ca[2] + w1 * cb[2] + w2 * cc[2];

                if let Some(texture) = tex {
                    let u = w0 * va.uv[0] + w1 * vb.uv[0] + w2 * vc.uv[0];
                    let v = w0 * va.uv[1] + w1 * vb.uv[1] + w2 * vc.uv[1];
                    let sample = texture.sample(u, v);
                    r *= sample[0];
                    g *= sample[1];
                    b *= sample[2];
                }

                fb.depth[idx] = z;
                let p = idx * 4;
                fb.rgba[p] = to_u8(r);
                fb.rgba[p + 1] = to_u8(g);
                fb.rgba[p + 2] = to_u8(b);
                fb.rgba[p + 3] = 255;
            }
        }

        if camera.render_mode == Model3dRenderMode::ShadedWireframe {
            let bias = 0.0008;
            let sa_w = Vec4::new(sa.x, sa.y, sa.z - bias, sa.w);
            let sb_w = Vec4::new(sb.x, sb.y, sb.z - bias, sb.w);
            let sc_w = Vec4::new(sc.x, sc.y, sc.z - bias, sc.w);
            draw_line_depth(fb, sa_w, sb_w, overlay_wire_color, 0.55);
            draw_line_depth(fb, sb_w, sc_w, overlay_wire_color, 0.55);
            draw_line_depth(fb, sc_w, sa_w, overlay_wire_color, 0.55);
        }
    }
}

fn render_point_cloud(
    fb: &mut Framebuffer,
    scene: &Model3dScene,
    vp: &Mat4,
    quality: RenderQuality,
) {
    let w_f = fb.width as f32;
    let h_f = fb.height as f32;
    let total = scene.vertices.len();
    let budget = match quality {
        RenderQuality::Interactive => 120_000,
        RenderQuality::Idle => 600_000,
    };
    let step = (total / budget).max(1);
    let mut i = 0;
    while i < total {
        let v = &scene.vertices[i];
        let clip = *vp * Vec4::new(v.position[0], v.position[1], v.position[2], 1.0);
        if clip.w > 0.05 {
            let inv_w = 1.0 / clip.w;
            let sz = clip.z * inv_w;
            if (-1.0..=1.0).contains(&sz) {
                let sx = ((clip.x * inv_w * 0.5 + 0.5) * w_f) as isize;
                let sy = ((0.5 - clip.y * inv_w * 0.5) * h_f) as isize;
                let (r, g, b) = (to_u8(v.color[0]), to_u8(v.color[1]), to_u8(v.color[2]));
                for dy in -1..=1 {
                    let py = sy + dy;
                    if py < 0 || py >= fb.height as isize {
                        continue;
                    }
                    for dx in -1..=1 {
                        let px = sx + dx;
                        if px >= 0 && px < fb.width as isize {
                            fb.put_pixel(px as usize, py as usize, sz, r, g, b);
                        }
                    }
                }
            }
        }
        i += step;
    }
}

fn draw_ground_grid(fb: &mut Framebuffer, vp: &Mat4, floor_y: f32, theme: RenderTheme) {
    let y = floor_y - 0.004;
    let extent = 2.0f32;
    let steps = 8i32;
    let grid_rgb = match theme {
        RenderTheme::Dark => (74u8, 82u8, 98u8),
        RenderTheme::Light => (170u8, 178u8, 192u8),
    };
    for i in -steps..=steps {
        if i == 0 {
            continue;
        }
        let t = (i as f32 / steps as f32) * extent;
        draw_world_segment(
            fb,
            vp,
            Vec3::new(-extent, y, t),
            Vec3::new(extent, y, t),
            grid_rgb,
            0.38,
        );
        draw_world_segment(
            fb,
            vp,
            Vec3::new(t, y, -extent),
            Vec3::new(t, y, extent),
            grid_rgb,
            0.38,
        );
    }
    draw_world_segment(
        fb,
        vp,
        Vec3::new(-extent, y, 0.0),
        Vec3::new(extent, y, 0.0),
        (210, 82, 82),
        0.65,
    );
    draw_world_segment(
        fb,
        vp,
        Vec3::new(0.0, y, -extent),
        Vec3::new(0.0, y, extent),
        (82, 136, 224),
        0.65,
    );
}

fn draw_world_segment(
    fb: &mut Framebuffer,
    vp: &Mat4,
    a: Vec3,
    b: Vec3,
    color: (u8, u8, u8),
    alpha: f32,
) {
    let mut ca = *vp * Vec4::new(a.x, a.y, a.z, 1.0);
    let mut cb = *vp * Vec4::new(b.x, b.y, b.z, 1.0);
    const NEAR_W: f32 = 0.06;
    if ca.w < NEAR_W && cb.w < NEAR_W {
        return;
    }
    if ca.w < NEAR_W {
        let t = (NEAR_W - ca.w) / (cb.w - ca.w);
        ca = ca.lerp(cb, t);
    } else if cb.w < NEAR_W {
        let t = (NEAR_W - cb.w) / (ca.w - cb.w);
        cb = cb.lerp(ca, t);
    }
    let w_f = fb.width as f32;
    let h_f = fb.height as f32;
    let sa = Vec4::new(
        (ca.x / ca.w * 0.5 + 0.5) * w_f,
        (0.5 - ca.y / ca.w * 0.5) * h_f,
        ca.z / ca.w,
        1.0 / ca.w,
    );
    let sb = Vec4::new(
        (cb.x / cb.w * 0.5 + 0.5) * w_f,
        (0.5 - cb.y / cb.w * 0.5) * h_f,
        cb.z / cb.w,
        1.0 / cb.w,
    );
    draw_line_depth(fb, sa, sb, color, alpha);
}

fn draw_line_depth(fb: &mut Framebuffer, a: Vec4, b: Vec4, color: (u8, u8, u8), alpha: f32) {
    let dx = b.x - a.x;
    let dy = b.y - a.y;
    let steps = dx.abs().max(dy.abs()).ceil() as usize;
    if steps == 0 || steps > 4096 {
        return;
    }
    let inv = 1.0 / steps as f32;
    let w_i = fb.width as isize;
    let h_i = fb.height as isize;
    for i in 0..=steps {
        let t = i as f32 * inv;
        let x = (a.x + dx * t) as isize;
        let y = (a.y + dy * t) as isize;
        if x < 0 || x >= w_i || y < 0 || y >= h_i {
            continue;
        }
        let z = a.z + (b.z - a.z) * t;
        if alpha >= 0.99 {
            fb.put_pixel(x as usize, y as usize, z, color.0, color.1, color.2);
        } else {
            fb.blend_pixel(x as usize, y as usize, z, color.0, color.1, color.2, alpha);
        }
    }
}

#[inline]
fn edge_fn(ax: f32, ay: f32, bx: f32, by: f32, px: f32, py: f32) -> f32 {
    (px - ax) * (by - ay) - (py - ay) * (bx - ax)
}

#[inline]
fn normal_to_rgb(n: Vec3) -> [f32; 3] {
    let n = n.normalize_or_zero();
    [n.x * 0.5 + 0.5, n.y * 0.5 + 0.5, n.z * 0.5 + 0.5]
}

#[inline]
fn shade_vertex(
    base: [f32; 3],
    normal: Vec3,
    view_dir: Vec3,
    key_dir: Vec3,
    fill_dir: Vec3,
    rim_dir: Vec3,
) -> [f32; 3] {
    let albedo = [base[0].max(0.10), base[1].max(0.10), base[2].max(0.10)];
    let hemi = normal.y * 0.5 + 0.5;
    let ambient = 0.25 + 0.16 * hemi;
    let key = normal.dot(key_dir).max(0.0);
    let fill = normal.dot(fill_dir).max(0.0);
    let rim = normal.dot(rim_dir).max(0.0);
    let half_vec = (key_dir + view_dir).normalize_or_zero();
    let spec = normal.dot(half_vec).max(0.0).powi(20) * 0.28;
    let fresnel = (1.0 - normal.dot(view_dir).abs()).powi(3) * 0.12;
    [
        albedo[0] * (ambient + key * 0.72 + fill * 0.24 + rim * 0.16) + spec + fresnel,
        albedo[1] * (ambient + key * 0.71 + fill * 0.26 + rim * 0.18) + spec + fresnel,
        albedo[2] * (ambient + key * 0.69 + fill * 0.30 + rim * 0.20) + spec + fresnel,
    ]
}

#[inline]
fn to_u8(v: f32) -> u8 {
    (v.clamp(0.0, 1.0) * 255.0 + 0.5) as u8
}
