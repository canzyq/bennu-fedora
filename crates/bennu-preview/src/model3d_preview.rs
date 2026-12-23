//! 3D 模型预览（GLB / glTF / OBJ / FBX / PLY）：解析、归一化场景、交互式相机与软件光栅化。
//!
//! 纯安全 Rust 实现，零外部原生 C/C++ 依赖，同时兼容 wgpu 与 tiny-skia 软件渲染器。

mod fbx;
mod gltf;
mod obj;
mod ply;
mod rasterizer;
#[cfg(test)]
mod tests;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use bennu_localization::tr;
use glam::{Vec2, Vec3};
use iced::widget::image;
use iced::Point;

pub use rasterizer::{render_scene, RenderQuality, RenderTheme};

/// 单个模型文件大小上限（512 MiB），防止异常超大文件撑爆内存。
pub const MAX_MODEL_FILE_BYTES: u64 = 512 * 1024 * 1024;
/// 解析顶点上限（支持高精度 3D 扫描与高模 GLB/FBX/OBJ/PLY）。
pub(crate) const MAX_PARSED_VERTICES: usize = 16_000_000;
/// 内存中保留的三角面上限；超过该数量的高模自动按步长均匀抽稀，不再报错拒绝预览。
const MAX_STORED_TRIANGLES: usize = 800_000;
/// 交互拖动时的 LOD 三角形上限（保证旋转流畅）。
const INTERACTIVE_TRIANGLE_BUDGET: usize = 80_000;
/// 静止高质量渲染的三角形上限。
const IDLE_TRIANGLE_BUDGET: usize = 400_000;
/// 材质默认漫反射色（中性黏土灰）。
pub(crate) const DEFAULT_BASE_COLOR: [f32; 3] = [0.76, 0.79, 0.84];
/// 单张漫反射贴图下采样上限边长（加快软件光栅化采样）。
pub(crate) const MAX_TEXTURE_EDGE: u32 = 512;

/// 支持的 3D 模型格式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Model3dFormat {
    Glb,
    Gltf,
    Obj,
    Fbx,
    Ply,
}

impl Model3dFormat {
    pub fn from_path(path: &Path) -> Option<Self> {
        let ext = path.extension()?.to_str()?.to_ascii_lowercase();
        match ext.as_str() {
            "glb" => Some(Self::Glb),
            "gltf" => Some(Self::Gltf),
            "obj" => Some(Self::Obj),
            "fbx" => Some(Self::Fbx),
            "ply" => Some(Self::Ply),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Glb => "GLB",
            Self::Gltf => "glTF",
            Self::Obj => "OBJ",
            Self::Fbx => "FBX",
            Self::Ply => "PLY",
        }
    }
}

/// 渲染模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Model3dRenderMode {
    #[default]
    Shaded,
    ShadedWireframe,
    Wireframe,
    Normals,
}

impl Model3dRenderMode {
    pub const ALL: [Self; 4] = [
        Self::Shaded,
        Self::ShadedWireframe,
        Self::Wireframe,
        Self::Normals,
    ];
}

/// 解码并下采样后的漫反射贴图（RGB8，行优先）。
#[derive(Debug, Clone)]
pub struct ModelTexture {
    pub width: u32,
    pub height: u32,
    pub rgb: Vec<u8>,
}

impl ModelTexture {
    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        let decoded = ::image::load_from_memory(bytes).ok()?;
        let resized = if decoded.width() > MAX_TEXTURE_EDGE || decoded.height() > MAX_TEXTURE_EDGE {
            decoded.resize(
                MAX_TEXTURE_EDGE,
                MAX_TEXTURE_EDGE,
                ::image::imageops::FilterType::Triangle,
            )
        } else {
            decoded
        };
        let rgb_img = resized.to_rgb8();
        let (width, height) = rgb_img.dimensions();
        if width == 0 || height == 0 {
            return None;
        }
        Some(Self {
            width,
            height,
            rgb: rgb_img.into_raw(),
        })
    }

    #[inline]
    pub fn sample(&self, u: f32, v: f32) -> [f32; 3] {
        let u = u.rem_euclid(1.0);
        let v = v.rem_euclid(1.0);
        let x = ((u * self.width as f32) as u32).min(self.width - 1);
        let y = ((v * self.height as f32) as u32).min(self.height - 1);
        let idx = ((y * self.width + x) * 3) as usize;
        [
            self.rgb[idx] as f32 * (1.0 / 255.0),
            self.rgb[idx + 1] as f32 * (1.0 / 255.0),
            self.rgb[idx + 2] as f32 * (1.0 / 255.0),
        ]
    }
}

/// 模型统计信息（展示在底部信息栏）。
#[derive(Debug, Clone, PartialEq)]
pub struct Model3dStats {
    pub vertices: usize,
    pub triangles: usize,
    pub meshes: usize,
    pub materials: usize,
    pub bounds_size: [f32; 3],
    pub is_point_cloud: bool,
}

/// 归一化后的 3D 场景（居中于原点，外接球半径为 1.0）。
#[derive(Debug, Clone)]
pub struct Model3dScene {
    pub format: Model3dFormat,
    pub positions: Vec<Vec3>,
    pub normals: Vec<Vec3>,
    pub colors: Vec<[f32; 3]>,
    pub uvs: Vec<[f32; 2]>,
    pub triangles: Vec<[u32; 3]>,
    /// 每个三角形对应的贴图索引（`u16::MAX` 表示无贴图，仅使用顶点/材质色）。
    pub tri_textures: Vec<u16>,
    /// 交互拖动时的抽样三角形下标（大模型保帧率用）。
    pub interactive_triangles: Vec<u32>,
    /// 静止渲染时的三角形下标（超大模型保上限用）。
    pub idle_triangles: Vec<u32>,
    pub textures: Vec<ModelTexture>,
    /// 归一化后底部 Y 坐标（用于放置参考地面网格）。
    pub min_y: f32,
    pub stats: Model3dStats,
}

/// 解析阶段用来组装几何数据的通用构建器。
pub(crate) struct SceneBuilder {
    pub(crate) format: Model3dFormat,
    pub(crate) positions: Vec<Vec3>,
    pub(crate) normals: Vec<Vec3>,
    pub(crate) has_explicit_normals: bool,
    pub(crate) colors: Vec<[f32; 3]>,
    pub(crate) uvs: Vec<[f32; 2]>,
    pub(crate) triangles: Vec<[u32; 3]>,
    pub(crate) tri_textures: Vec<u16>,
    /// 原始总三角面数（高模抽稀前）。
    pub(crate) total_triangles: usize,
    /// 自适应抽稀步长（1 = 无抽稀；每超 `MAX_STORED_TRIANGLES` 翻倍并原地减半）。
    tri_stride: usize,
    tri_seen: usize,
    pub(crate) textures: Vec<ModelTexture>,
    pub(crate) meshes: usize,
    pub(crate) materials: usize,
}

pub(crate) const NO_TEXTURE: u16 = u16::MAX;

impl SceneBuilder {
    pub(crate) fn new(format: Model3dFormat) -> Self {
        Self {
            format,
            positions: Vec::new(),
            normals: Vec::new(),
            has_explicit_normals: false,
            colors: Vec::new(),
            uvs: Vec::new(),
            triangles: Vec::new(),
            tri_textures: Vec::new(),
            total_triangles: 0,
            tri_stride: 1,
            tri_seen: 0,
            textures: Vec::new(),
            meshes: 0,
            materials: 0,
        }
    }

    pub(crate) fn add_texture(&mut self, texture: ModelTexture) -> u16 {
        if self.textures.len() >= (NO_TEXTURE as usize) {
            return NO_TEXTURE;
        }
        let id = self.textures.len() as u16;
        self.textures.push(texture);
        id
    }

    pub(crate) fn push_vertex(
        &mut self,
        pos: Vec3,
        normal: Option<Vec3>,
        color: [f32; 3],
        uv: [f32; 2],
    ) -> Result<u32, String> {
        if self.positions.len() >= MAX_PARSED_VERTICES {
            return Err(tr!("This 3D model has too many vertices to preview safely"));
        }
        let idx = self.positions.len() as u32;
        self.positions.push(pos);
        if let Some(n) = normal {
            self.has_explicit_normals = true;
            self.normals.push(n);
        } else {
            self.normals.push(Vec3::ZERO);
        }
        self.colors.push(color);
        self.uvs.push(uv);
        Ok(idx)
    }

    pub(crate) fn push_triangle(&mut self, a: u32, b: u32, c: u32, tex: u16) -> Result<(), String> {
        let n = self.positions.len() as u32;
        if a < n && b < n && c < n && a != b && b != c && a != c {
            self.total_triangles += 1;
            let seen = self.tri_seen;
            self.tri_seen += 1;
            if seen % self.tri_stride == 0 {
                if self.triangles.len() >= MAX_STORED_TRIANGLES {
                    // 原地保留偶数下标并翻倍抽稀步长，保证 O(1) 内存上限且覆盖全模型
                    let mut write = 0;
                    for read in (0..self.triangles.len()).step_by(2) {
                        self.triangles[write] = self.triangles[read];
                        self.tri_textures[write] = self.tri_textures[read];
                        write += 1;
                    }
                    self.triangles.truncate(write);
                    self.tri_textures.truncate(write);
                    self.tri_stride = self.tri_stride.saturating_mul(2);
                    if seen % self.tri_stride != 0 {
                        return Ok(());
                    }
                }
                self.triangles.push([a, b, c]);
                self.tri_textures.push(tex);
            }
        }
        Ok(())
    }

    pub(crate) fn finish(mut self) -> Result<Model3dScene, String> {
        if self.positions.is_empty() {
            return Err(tr!("This 3D model contains no geometry"));
        }

        // 计算包围盒（跳过 NaN / 无穷大脏数据）
        let mut min = Vec3::splat(f32::INFINITY);
        let mut max = Vec3::splat(f32::NEG_INFINITY);
        let mut valid_any = false;
        for p in &mut self.positions {
            if !p.is_finite() {
                *p = Vec3::ZERO;
                continue;
            }
            min = min.min(*p);
            max = max.max(*p);
            valid_any = true;
        }
        if !valid_any {
            return Err(tr!("This 3D model contains no valid vertices"));
        }

        let bounds_size = [
            (max.x - min.x).abs(),
            (max.y - min.y).abs(),
            (max.z - min.z).abs(),
        ];
        let center = (min + max) * 0.5;
        let half_extent = (max - min) * 0.5;
        let radius = half_extent.length().max(1e-5);
        let inv_scale = 1.0 / radius;

        for p in &mut self.positions {
            *p = (*p - center) * inv_scale;
        }
        let min_y = (min.y - center.y) * inv_scale;

        let original_vertices = self.positions.len();
        let original_triangles = self.total_triangles.max(self.triangles.len());
        let is_point_cloud = self.triangles.is_empty();

        // 若高模经过抽稀，压缩顶点数组只保留被引用的顶点，大幅减少每帧投影开销与内存占用
        if !is_point_cloud && self.tri_stride > 1 {
            let mut remap = vec![u32::MAX; self.positions.len()];
            let mut new_pos = Vec::new();
            let mut new_norm = Vec::new();
            let mut new_col = Vec::new();
            let mut new_uv = Vec::new();
            for tri in &mut self.triangles {
                for idx in tri.iter_mut() {
                    let old = *idx as usize;
                    let mapped = remap[old];
                    if mapped == u32::MAX {
                        let next = new_pos.len() as u32;
                        remap[old] = next;
                        new_pos.push(self.positions[old]);
                        new_norm.push(self.normals[old]);
                        new_col.push(self.colors[old]);
                        new_uv.push(self.uvs[old]);
                        *idx = next;
                    } else {
                        *idx = mapped;
                    }
                }
            }
            self.positions = new_pos;
            self.normals = new_norm;
            self.colors = new_col;
            self.uvs = new_uv;
        }

        // 补算缺失或退化的法线（已有完整法线时跳过全量累加，提速高模加载）
        if !is_point_cloud {
            let needs_recompute = !self.has_explicit_normals
                || self
                    .normals
                    .iter()
                    .any(|n| !n.is_finite() || n.length_squared() < 1e-8);
            if needs_recompute {
                let mut accum = vec![Vec3::ZERO; self.positions.len()];
                for &[ia, ib, ic] in &self.triangles {
                    let pa = self.positions[ia as usize];
                    let pb = self.positions[ib as usize];
                    let pc = self.positions[ic as usize];
                    let fn_vec = (pb - pa).cross(pc - pa);
                    if fn_vec.length_squared() > 1e-12 {
                        accum[ia as usize] += fn_vec;
                        accum[ib as usize] += fn_vec;
                        accum[ic as usize] += fn_vec;
                    }
                }
                for (i, n) in self.normals.iter_mut().enumerate() {
                    if !self.has_explicit_normals || !n.is_finite() || n.length_squared() < 1e-8 {
                        let computed = accum[i];
                        *n = if computed.length_squared() > 1e-12 {
                            computed.normalize()
                        } else {
                            Vec3::Y
                        };
                    } else {
                        *n = n.normalize();
                    }
                }
            } else {
                for n in &mut self.normals {
                    *n = n.normalize();
                }
            }
        } else {
            for n in &mut self.normals {
                if !n.is_finite() || n.length_squared() < 1e-8 {
                    *n = Vec3::Y;
                } else {
                    *n = n.normalize();
                }
            }
        }

        let stats = Model3dStats {
            vertices: original_vertices,
            triangles: original_triangles,
            meshes: self.meshes.max(1),
            materials: self.materials,
            bounds_size,
            is_point_cloud,
        };

        let interactive_triangles = sampled_indices(self.triangles.len(), INTERACTIVE_TRIANGLE_BUDGET);
        let idle_triangles = sampled_indices(self.triangles.len(), IDLE_TRIANGLE_BUDGET);

        Ok(Model3dScene {
            format: self.format,
            positions: self.positions,
            normals: self.normals,
            colors: self.colors,
            uvs: self.uvs,
            triangles: self.triangles,
            tri_textures: self.tri_textures,
            interactive_triangles,
            idle_triangles,
            textures: self.textures,
            min_y,
            stats,
        })
    }
}

fn sampled_indices(total: usize, budget: usize) -> Vec<u32> {
    if total <= budget {
        return (0..total as u32).collect();
    }
    let mut out = Vec::with_capacity(budget);
    let step = total as f64 / budget as f64;
    for i in 0..budget {
        let idx = ((i as f64) * step) as usize;
        out.push(idx.min(total - 1) as u32);
    }
    out
}

/// 交互式轨道相机状态。
#[derive(Debug, Clone)]
pub struct Model3dCamera {
    pub yaw: f32,
    pub pitch: f32,
    pub distance: f32,
    pub pan: Vec2,
    pub render_mode: Model3dRenderMode,
    pub show_grid: bool,
    pub drag_last: Option<Point>,
}

impl Default for Model3dCamera {
    fn default() -> Self {
        Self {
            yaw: 0.65,
            pitch: 0.36,
            distance: 2.85,
            pan: Vec2::ZERO,
            render_mode: Model3dRenderMode::Shaded,
            show_grid: true,
            drag_last: None,
        }
    }
}

impl Model3dCamera {
    pub fn reset(&mut self) {
        let mode = self.render_mode;
        let grid = self.show_grid;
        *self = Self::default();
        self.render_mode = mode;
        self.show_grid = grid;
    }

    pub fn orbit_by(&mut self, dx: f32, dy: f32) {
        const SENSITIVITY: f32 = 0.0085;
        self.yaw -= dx * SENSITIVITY;
        self.pitch = (self.pitch + dy * SENSITIVITY).clamp(-1.48, 1.48);
    }

    pub fn zoom_by(&mut self, factor: f32) {
        self.distance = (self.distance * factor).clamp(0.55, 10.0);
    }
}

/// 3D 预览面板的运行时状态（存放在 `PreviewContent::Model3d` 中）。
#[derive(Debug, Clone)]
pub struct Model3dPreview {
    pub path: PathBuf,
    pub scene: Arc<Model3dScene>,
    pub camera: Model3dCamera,
    pub frame: image::Handle,
    pub theme: RenderTheme,
}

impl Model3dPreview {
    pub fn new(path: PathBuf, scene: Arc<Model3dScene>) -> Self {
        let camera = Model3dCamera::default();
        let theme = RenderTheme::Dark;
        let frame = render_scene(&scene, &camera, RenderQuality::Idle, theme);
        Self {
            path,
            scene,
            camera,
            frame,
            theme,
        }
    }

    pub fn rerender(&mut self, quality: RenderQuality) {
        self.frame = render_scene(&self.scene, &self.camera, quality, self.theme);
    }
}

/// 3D 预览交互消息。
#[derive(Debug, Clone)]
pub enum Model3dPreviewMessage {
    PointerPressed(Point),
    PointerMoved(Point),
    PointerReleased,
    Scrolled(f32),
    ZoomIn,
    ZoomOut,
    ResetCamera,
    RenderModeSelected(Model3dRenderMode),
    GridToggled,
}

/// 异步解析本地 3D 模型文件并生成初始预览帧。
pub async fn load_model3d_preview(path: PathBuf) -> Result<Model3dPreview, String> {
    tokio::task::spawn_blocking(move || load_model3d_sync(&path))
        .await
        .map_err(|err| err.to_string())?
}

fn load_model3d_sync(path: &Path) -> Result<Model3dPreview, String> {
    let format = Model3dFormat::from_path(path)
        .ok_or_else(|| tr!("Unsupported 3D model format"))?;
    let meta = std::fs::metadata(path).map_err(|err| tr!("Could not read this 3D model: %1", err))?;
    if meta.len() > MAX_MODEL_FILE_BYTES {
        return Err(tr!(
            "This 3D model is larger than %1 and cannot be previewed",
            crate::formatting::format_file_size(MAX_MODEL_FILE_BYTES)
        ));
    }
    let bytes =
        std::fs::read(path).map_err(|err| tr!("Could not read this 3D model: %1", err))?;

    let scene = parse_model3d(path, format, &bytes)
        .map_err(|err| tr!("Could not read this 3D model: %1", err))?;
    Ok(Model3dPreview::new(path.to_path_buf(), Arc::new(scene)))
}

pub(crate) fn parse_model3d(
    path: &Path,
    format: Model3dFormat,
    bytes: &[u8],
) -> Result<Model3dScene, String> {
    match format {
        Model3dFormat::Glb => gltf::parse_glb(path, bytes),
        Model3dFormat::Gltf => gltf::parse_gltf(path, bytes),
        Model3dFormat::Obj => obj::parse_obj(path, bytes),
        Model3dFormat::Ply => ply::parse_ply(bytes),
        Model3dFormat::Fbx => fbx::parse_fbx(bytes),
    }
}

/// 在同级目录内安全解析外部引用文件（glTF `.bin`/贴图、OBJ `.mtl`/贴图），防止路径穿越。
pub(crate) fn read_sibling_asset(base_file: &Path, relative_uri: &str) -> Option<Vec<u8>> {
    let parent = base_file.parent()?;
    let canonical_parent = std::fs::canonicalize(parent).ok()?;
    let decoded = percent_decode_simple(relative_uri.trim());
    if decoded.contains('\0') || decoded.starts_with('/') || decoded.starts_with('\\') {
        return None;
    }
    let candidate = canonical_parent.join(decoded.replace('\\', "/"));
    let canonical = std::fs::canonicalize(candidate).ok()?;
    if !canonical.starts_with(&canonical_parent) {
        return None;
    }
    let meta = std::fs::metadata(&canonical).ok()?;
    if !meta.is_file() || meta.len() > MAX_MODEL_FILE_BYTES {
        return None;
    }
    std::fs::read(&canonical).ok()
}

fn percent_decode_simple(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}
