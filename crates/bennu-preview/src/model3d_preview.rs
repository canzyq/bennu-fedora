//! 3D 模型预览（GLB / glTF / OBJ / FBX / PLY）：解析、归一化 PBR 场景、交互式相机、
//! wgpu 硬件 PBR 工作室渲染与 tiny-skia 软件渲染兜底。
//!
//! 纯安全 Rust 实现，零外部原生 C/C++ 依赖，完整保留所有三角面（不抽条、无条纹），
//! 显卡路径原生支持 4× MSAA、Cook-Torrance GGX PBR、程序化工作室 HDRI 反射与 ACES 色调映射。

mod fbx;
mod gltf;
pub(crate) mod gpu_surface;
mod obj;
mod ply;
mod rasterizer;
#[cfg(test)]
mod tests;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use bennu_localization::tr;
use bytemuck::{Pod, Zeroable};
use glam::{Vec2, Vec3};
use iced::Point;

pub use rasterizer::{render_scene, RenderQuality, RenderTheme};

/// 单个模型文件大小上限（512 MiB）。
pub const MAX_MODEL_FILE_BYTES: u64 = 512 * 1024 * 1024;
/// 解析顶点上限（支持高精度 3D 扫描与高模）。
pub(crate) const MAX_PARSED_VERTICES: usize = 16_000_000;
/// 解析三角面上限（GPU 完整渲染所有三角面，不做抽条破坏外壳）。
pub(crate) const MAX_PARSED_TRIANGLES: usize = 16_000_000;
/// 材质默认漫反射色（F3D 风格柔和工作室陶土灰）。
pub(crate) const DEFAULT_BASE_COLOR: [f32; 3] = [0.76, 0.78, 0.82];
/// 默认金属度与粗糙度。
pub(crate) const DEFAULT_METALLIC: f32 = 0.05;
pub(crate) const DEFAULT_ROUGHNESS: f32 = 0.48;
/// 单张漫反射贴图下采样上限边长（GPU 上传迅速且细节清晰）。
pub(crate) const MAX_TEXTURE_EDGE: u32 = 1024;

static NEXT_SCENE_ID: AtomicU64 = AtomicU64::new(1);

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

    pub(crate) fn shader_mode(self) -> u32 {
        match self {
            Self::Shaded => 0,
            Self::ShadedWireframe => 1,
            Self::Wireframe => 2,
            Self::Normals => 3,
        }
    }
}

/// 解码并下采样后的漫反射贴图（RGBA8，行优先，可直接上传 `wgpu::TextureFormat::Rgba8UnormSrgb`）。
#[derive(Debug, Clone)]
pub struct ModelTexture {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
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
        let rgba_img = resized.to_rgba8();
        let (width, height) = rgba_img.dimensions();
        if width == 0 || height == 0 {
            return None;
        }
        Some(Self {
            width,
            height,
            rgba: rgba_img.into_raw(),
        })
    }

    #[inline]
    pub fn sample(&self, u: f32, v: f32) -> [f32; 3] {
        let u = u.rem_euclid(1.0);
        let v = v.rem_euclid(1.0);
        let x = ((u * self.width as f32) as u32).min(self.width - 1);
        let y = ((v * self.height as f32) as u32).min(self.height - 1);
        let idx = ((y * self.width + x) * 4) as usize;
        [
            self.rgba[idx] as f32 * (1.0 / 255.0),
            self.rgba[idx + 1] as f32 * (1.0 / 255.0),
            self.rgba[idx + 2] as f32 * (1.0 / 255.0),
        ]
    }
}

/// 紧凑 GPU 顶点格式（52 字节/顶点，与 `model3d.wgsl` 的 vertex buffer layout 一一对应）。
#[repr(C)]
#[derive(Debug, Clone, Copy, Pod, Zeroable)]
pub struct GpuVertex {
    pub position: [f32; 3],
    pub normal: [f32; 3],
    pub color: [f32; 3],
    pub uv: [f32; 2],
    /// `[metallic, roughness]`
    pub mat_params: [f32; 2],
}

/// 按贴图分组的绘制批次（单个 `draw_indexed` 即可画完整批同材质三角面）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Model3dBatch {
    pub index_offset: u32,
    pub index_count: u32,
    pub texture_id: u16,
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

/// 归一化后的完整 3D 场景（居中于原点，外接球半径为 1.0）。
#[derive(Debug, Clone)]
pub struct Model3dScene {
    pub id: u64,
    pub format: Model3dFormat,
    pub vertices: Vec<GpuVertex>,
    /// 按 `batches` 分组排列的完整三角形索引（每 3 个一组），不丢失任何三角面。
    pub indices: Vec<u32>,
    pub batches: Vec<Model3dBatch>,
    pub textures: Vec<ModelTexture>,
    /// 归一化后底部 Y 坐标（用于放置 F3D 风格参考地面与阴影）。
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
    pub(crate) mat_params: Vec<[f32; 2]>,
    pub(crate) triangles: Vec<[u32; 3]>,
    pub(crate) tri_textures: Vec<u16>,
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
            mat_params: Vec::new(),
            triangles: Vec::new(),
            tri_textures: Vec::new(),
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
        self.push_vertex_pbr(pos, normal, color, uv, DEFAULT_METALLIC, DEFAULT_ROUGHNESS)
    }

    pub(crate) fn push_vertex_pbr(
        &mut self,
        pos: Vec3,
        normal: Option<Vec3>,
        color: [f32; 3],
        uv: [f32; 2],
        metallic: f32,
        roughness: f32,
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
        self.mat_params.push([
            metallic.clamp(0.0, 1.0),
            roughness.clamp(0.06, 1.0),
        ]);
        Ok(idx)
    }

    pub(crate) fn push_triangle(&mut self, a: u32, b: u32, c: u32, tex: u16) -> Result<(), String> {
        if self.triangles.len() >= MAX_PARSED_TRIANGLES {
            return Err(tr!("This 3D model has too many triangles to preview safely"));
        }
        let n = self.positions.len() as u32;
        if a < n && b < n && c < n && a != b && b != c && a != c {
            self.triangles.push([a, b, c]);
            self.tri_textures.push(tex);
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

        let is_point_cloud = self.triangles.is_empty();

        // 补算缺失或退化的法线（已有完整法线时跳过全量累加，显著提速高模加载）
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

        // 打包 GPU 顶点数组
        let mut vertices = Vec::with_capacity(self.positions.len());
        for i in 0..self.positions.len() {
            vertices.push(GpuVertex {
                position: self.positions[i].to_array(),
                normal: self.normals[i].to_array(),
                color: self.colors[i],
                uv: self.uvs[i],
                mat_params: self.mat_params[i],
            });
        }

        // 按贴图 ID 分组打包索引，避免 GPU 绘制频繁切换贴图绑定
        let mut grouped: BTreeMap<u16, Vec<u32>> = BTreeMap::new();
        for (tri, &tex) in self.triangles.iter().zip(self.tri_textures.iter()) {
            let bucket = grouped.entry(tex).or_default();
            bucket.push(tri[0]);
            bucket.push(tri[1]);
            bucket.push(tri[2]);
        }

        let mut indices = Vec::with_capacity(self.triangles.len() * 3);
        let mut batches = Vec::with_capacity(grouped.len());
        for (texture_id, bucket) in grouped {
            if bucket.is_empty() {
                continue;
            }
            let index_offset = indices.len() as u32;
            let index_count = bucket.len() as u32;
            indices.extend_from_slice(&bucket);
            batches.push(Model3dBatch {
                index_offset,
                index_count,
                texture_id,
            });
        }

        let stats = Model3dStats {
            vertices: vertices.len(),
            triangles: self.triangles.len(),
            meshes: self.meshes.max(1),
            materials: self.materials,
            bounds_size,
            is_point_cloud,
        };

        Ok(Model3dScene {
            id: NEXT_SCENE_ID.fetch_add(1, Ordering::Relaxed),
            format: self.format,
            vertices,
            indices,
            batches,
            textures: self.textures,
            min_y,
            stats,
        })
    }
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
            pitch: 0.34,
            distance: 2.75,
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
        self.distance = (self.distance * factor).clamp(0.45, 12.0);
    }

    /// 用于 GPU `Primitive::repeats` 比较的渲染参数快照。
    pub(crate) fn render_signature(&self) -> CameraRenderSignature {
        CameraRenderSignature {
            yaw_bits: self.yaw.to_bits(),
            pitch_bits: self.pitch.to_bits(),
            distance_bits: self.distance.to_bits(),
            pan_x_bits: self.pan.x.to_bits(),
            pan_y_bits: self.pan.y.to_bits(),
            render_mode: self.render_mode,
            show_grid: self.show_grid,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CameraRenderSignature {
    yaw_bits: u32,
    pitch_bits: u32,
    distance_bits: u32,
    pan_x_bits: u32,
    pan_y_bits: u32,
    render_mode: Model3dRenderMode,
    show_grid: bool,
}

/// 3D 预览面板的运行时状态（存放在 `PreviewContent::Model3d` 中）。
#[derive(Debug, Clone)]
pub struct Model3dPreview {
    pub path: PathBuf,
    pub scene: Arc<Model3dScene>,
    pub camera: Model3dCamera,
    pub theme: RenderTheme,
    /// 软件渲染器（tiny-skia）才会用到的按需缓存图；wgpu 显卡路径完全绕过 CPU 光栅化。
    pub(crate) software_frame: Option<iced::widget::image::Handle>,
    pub(crate) software_quality: RenderQuality,
}

impl Model3dPreview {
    pub fn new(path: PathBuf, scene: Arc<Model3dScene>) -> Self {
        Self {
            path,
            scene,
            camera: Model3dCamera::default(),
            theme: RenderTheme::Dark,
            software_frame: None,
            software_quality: RenderQuality::Idle,
        }
    }

    /// 相机或模式改变时使软件兜底帧失效；显卡路径直接读取最新 `camera` 并在下一帧零拷贝渲染。
    pub fn invalidate_frame(&mut self, quality: RenderQuality) {
        self.software_frame = None;
        self.software_quality = quality;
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

/// 异步解析本地 3D 模型文件（不阻塞主线程，GPU 路径无需 CPU 预光栅化）。
pub async fn load_model3d_preview(path: PathBuf) -> Result<Model3dPreview, String> {
    tokio::task::spawn_blocking(move || load_model3d_sync(&path))
        .await
        .map_err(|err| err.to_string())?
}

fn load_model3d_sync(path: &Path) -> Result<Model3dPreview, String> {
    let format =
        Model3dFormat::from_path(path).ok_or_else(|| tr!("Unsupported 3D model format"))?;
    let meta =
        std::fs::metadata(path).map_err(|err| tr!("Could not read this 3D model: %1", err))?;
    if meta.len() > MAX_MODEL_FILE_BYTES {
        return Err(tr!(
            "This 3D model is larger than %1 and cannot be previewed",
            crate::formatting::format_file_size(MAX_MODEL_FILE_BYTES)
        ));
    }
    let bytes = std::fs::read(path).map_err(|err| tr!("Could not read this 3D model: %1", err))?;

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
