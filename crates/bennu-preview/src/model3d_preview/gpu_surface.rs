//! 3D 模型 GPU 渲染部件（wgpu 4× MSAA + Cook-Torrance GGX PBR + 程序化工作室 HDRI）。
//!
//! 显卡路径（`FallbackRenderer::Primary`）直接把归一化网格与贴图常驻显存，旋转/缩放每帧仅更新
//! 144 字节相机 Uniform，完整渲染所有三角面（零抽条、无条纹、60+ FPS）。
//! 软件渲染兜底（`FallbackRenderer::Secondary`）自动退回到 `rasterizer::render_scene`。

use std::sync::Arc;

use bytemuck::{Pod, Zeroable};
use glam::{Mat4, Vec3};
use iced::advanced::image::{self as advanced_image, Renderer as _};
use iced::advanced::widget::Tree;
use iced::advanced::{layout, mouse, renderer, Layout, Widget};
use iced::widget::shader::{self, Viewport};
use iced::{wgpu, Element, Length, Rectangle, Size, Theme};
use iced_renderer::fallback::Renderer as FallbackRenderer;
use iced_renderer::wgpu::primitive::Renderer as _;

use crate::model3d_preview::rasterizer::{render_scene, RenderQuality, RenderTheme};
use crate::model3d_preview::{
    CameraRenderSignature, GpuVertex, Model3dBatch, Model3dCamera, Model3dPreview,
    Model3dRenderMode, Model3dScene, NO_TEXTURE,
};

/// 4× MSAA（WebGPU 核心规范保证支持，消除边缘锯齿与网格闪烁）。
const MSAA_SAMPLES: u32 = 4;
/// 线框边索引上限（600 万条边 = 200 万三角面完整线框，避免超大扫描模型线框模式占爆显存）。
const MAX_WIRE_SEGMENTS: usize = 6_000_000;
/// 多少次 `trim()` 未使用就释放显存中的模型与离屏纹理。
const IDLE_TRIMS_BEFORE_RELEASE: u32 = 180;

/// 与 `model3d.wgsl` 中 `Uniforms` 严格对齐（144 字节）。
#[repr(C)]
#[derive(Debug, Clone, Copy, Pod, Zeroable)]
struct Uniforms {
    view_proj: [[f32; 4]; 4],
    eye_pos: [f32; 4],
    cam_right: [f32; 4],
    cam_up: [f32; 4],
    cam_forward: [f32; 4],
    flags: [f32; 4],
}

/// 构造填满可用空间的 3D 交互视口部件（自动随 Iced 主题切换深浅工作室背景）。
pub(crate) fn model3d_surface<'a, Message: 'a>(model: &Model3dPreview) -> Element<'a, Message> {
    Element::new(Model3dSurface {
        scene: Arc::clone(&model.scene),
        camera: model.camera.clone(),
        software_quality: model.software_quality,
        software_frame: model.software_frame.clone(),
    })
}

struct Model3dSurface {
    scene: Arc<Model3dScene>,
    camera: Model3dCamera,
    software_quality: RenderQuality,
    software_frame: Option<iced::widget::image::Handle>,
}

impl<Message> Widget<Message, Theme, iced::Renderer> for Model3dSurface {
    fn size(&self) -> Size<Length> {
        Size::new(Length::Fill, Length::Fill)
    }

    fn layout(
        &mut self,
        _tree: &mut Tree,
        _renderer: &iced::Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        layout::Node::new(limits.max())
    }

    fn draw(
        &self,
        _tree: &Tree,
        renderer: &mut iced::Renderer,
        theme: &Theme,
        _style: &renderer::Style,
        layout: Layout<'_>,
        _cursor: mouse::Cursor,
        _viewport: &Rectangle,
    ) {
        let bounds = layout.bounds();
        if bounds.width < 1.0 || bounds.height < 1.0 {
            return;
        }
        let render_theme = if theme.extended_palette().is_dark {
            RenderTheme::Dark
        } else {
            RenderTheme::Light
        };

        match renderer {
            FallbackRenderer::Primary(gpu) => {
                gpu.draw_primitive(
                    bounds,
                    Model3dPrimitive {
                        scene: Arc::clone(&self.scene),
                        camera: self.camera.clone(),
                        camera_sig: self.camera.render_signature(),
                        theme: render_theme,
                    },
                );
            }
            FallbackRenderer::Secondary(software) => {
                let handle = self.software_frame.clone().unwrap_or_else(|| {
                    render_scene(&self.scene, &self.camera, self.software_quality, render_theme)
                });
                software.draw_image(
                    advanced_image::Image::new(handle)
                        .filter_method(advanced_image::FilterMethod::Linear),
                    bounds,
                    bounds,
                );
            }
        }
    }
}

#[derive(Debug)]
struct Model3dPrimitive {
    scene: Arc<Model3dScene>,
    camera: Model3dCamera,
    camera_sig: CameraRenderSignature,
    theme: RenderTheme,
}

impl shader::Primitive for Model3dPrimitive {
    type Pipeline = Model3dPipeline;

    fn prepare(
        &self,
        pipeline: &mut Model3dPipeline,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        bounds: &Rectangle,
        viewport: &Viewport,
    ) {
        pipeline.prepare(device, queue, self, bounds, viewport);
    }

    fn draw(&self, _pipeline: &Model3dPipeline, _render_pass: &mut wgpu::RenderPass<'_>) -> bool {
        // 返回 false 让 iced_wgpu 交出 CommandEncoder，以便我们先做 4× MSAA + Depth32Float 离屏渲染再 Blit。
        false
    }

    fn render(
        &self,
        pipeline: &Model3dPipeline,
        encoder: &mut wgpu::CommandEncoder,
        target: &wgpu::TextureView,
        clip_bounds: &Rectangle<u32>,
    ) {
        pipeline.render(self, encoder, target, clip_bounds);
    }

    fn repeats(&self, previous: &Self) -> bool {
        self.scene.id == previous.scene.id
            && self.camera_sig == previous.camera_sig
            && self.theme == previous.theme
    }
}

/// 所有 3D 预览共用的 wgpu 管线、当前常驻显存的场景与 4× MSAA 离屏目标。
struct Model3dPipeline {
    backdrop_pipeline: wgpu::RenderPipeline,
    mesh_tri_pipeline: wgpu::RenderPipeline,
    mesh_point_pipeline: wgpu::RenderPipeline,
    wire_pipeline: wgpu::RenderPipeline,
    grid_pipeline: wgpu::RenderPipeline,
    blit_pipeline: wgpu::RenderPipeline,

    texture_bind_layout: wgpu::BindGroupLayout,
    repeat_sampler: wgpu::Sampler,
    clamp_sampler: wgpu::Sampler,
    white_texture_bind_group: wgpu::BindGroup,

    uniform_buffer: wgpu::Buffer,
    uniform_bind_group: wgpu::BindGroup,
    target_is_srgb: bool,

    offscreen: Option<OffscreenTarget>,
    gpu_scene: Option<GpuScene>,

    used_since_trim: bool,
    idle_trims: u32,
}

struct OffscreenTarget {
    width: u32,
    height: u32,
    msaa_color_view: wgpu::TextureView,
    msaa_depth_view: wgpu::TextureView,
    resolved_color_view: wgpu::TextureView,
    blit_bind_group: wgpu::BindGroup,
}

struct GpuScene {
    scene_id: u64,
    vertex_buffer: wgpu::Buffer,
    vertex_count: u32,
    index_buffer: Option<wgpu::Buffer>,
    batches: Vec<Model3dBatch>,
    texture_bind_groups: Vec<wgpu::BindGroup>,
    /// 线框边索引（仅当用户切换到线框或线框叠加模式时按需构建）。
    wire_index_buffer: Option<wgpu::Buffer>,
    wire_index_count: u32,
    is_point_cloud: bool,
}

impl shader::Pipeline for Model3dPipeline {
    fn new(device: &wgpu::Device, queue: &wgpu::Queue, format: wgpu::TextureFormat) -> Self {
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("bennu_preview.model3d.shader"),
            source: wgpu::ShaderSource::Wgsl(include_str!("model3d.wgsl").into()),
        });

        let uniform_bind_layout =
            device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("bennu_preview.model3d.uniform_layout"),
                entries: &[wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: wgpu::BufferSize::new(
                            std::mem::size_of::<Uniforms>() as u64,
                        ),
                    },
                    count: None,
                }],
            });

        let texture_bind_layout =
            device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("bennu_preview.model3d.texture_layout"),
                entries: &[
                    wgpu::BindGroupLayoutEntry {
                        binding: 0,
                        visibility: wgpu::ShaderStages::FRAGMENT,
                        ty: wgpu::BindingType::Texture {
                            sample_type: wgpu::TextureSampleType::Float { filterable: true },
                            view_dimension: wgpu::TextureViewDimension::D2,
                            multisampled: false,
                        },
                        count: None,
                    },
                    wgpu::BindGroupLayoutEntry {
                        binding: 1,
                        visibility: wgpu::ShaderStages::FRAGMENT,
                        ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                        count: None,
                    },
                ],
            });

        let uniform_only_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("bennu_preview.model3d.uniform_only_pipeline_layout"),
            bind_group_layouts: &[&uniform_bind_layout],
            push_constant_ranges: &[],
        });

        let textured_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("bennu_preview.model3d.textured_pipeline_layout"),
            bind_group_layouts: &[&uniform_bind_layout, &texture_bind_layout],
            push_constant_ranges: &[],
        });

        let offscreen_format = wgpu::TextureFormat::Rgba8Unorm;
        let msaa_state = wgpu::MultisampleState {
            count: MSAA_SAMPLES,
            mask: !0,
            alpha_to_coverage_enabled: false,
        };

        let vertex_attributes = [
            wgpu::VertexAttribute {
                offset: 0,
                shader_location: 0,
                format: wgpu::VertexFormat::Float32x3,
            },
            wgpu::VertexAttribute {
                offset: 12,
                shader_location: 1,
                format: wgpu::VertexFormat::Float32x3,
            },
            wgpu::VertexAttribute {
                offset: 24,
                shader_location: 2,
                format: wgpu::VertexFormat::Float32x3,
            },
            wgpu::VertexAttribute {
                offset: 36,
                shader_location: 3,
                format: wgpu::VertexFormat::Float32x2,
            },
            wgpu::VertexAttribute {
                offset: 44,
                shader_location: 4,
                format: wgpu::VertexFormat::Float32x2,
            },
        ];
        let vertex_buffer_layout = wgpu::VertexBufferLayout {
            array_stride: std::mem::size_of::<GpuVertex>() as u64,
            step_mode: wgpu::VertexStepMode::Vertex,
            attributes: &vertex_attributes,
        };

        let backdrop_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("bennu_preview.model3d.backdrop"),
            layout: Some(&uniform_only_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_fullscreen"),
                buffers: &[],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_backdrop"),
                targets: &[Some(wgpu::ColorTargetState {
                    format: offscreen_format,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: Some(wgpu::DepthStencilState {
                format: wgpu::TextureFormat::Depth32Float,
                depth_write_enabled: false,
                depth_compare: wgpu::CompareFunction::Always,
                stencil: wgpu::StencilState::default(),
                bias: wgpu::DepthBiasState::default(),
            }),
            multisample: msaa_state,
            multiview: None,
            cache: None,
        });

        let mesh_depth_state = wgpu::DepthStencilState {
            format: wgpu::TextureFormat::Depth32Float,
            depth_write_enabled: true,
            depth_compare: wgpu::CompareFunction::Less,
            stencil: wgpu::StencilState::default(),
            bias: wgpu::DepthBiasState::default(),
        };

        let mesh_tri_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("bennu_preview.model3d.mesh_tri"),
            layout: Some(&textured_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_mesh"),
                buffers: &[vertex_buffer_layout.clone()],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_mesh"),
                targets: &[Some(wgpu::ColorTargetState {
                    format: offscreen_format,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            }),
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::TriangleList,
                cull_mode: None, // 双面渲染：开放壳体与反向法线模型永不镂空
                ..wgpu::PrimitiveState::default()
            },
            depth_stencil: Some(mesh_depth_state.clone()),
            multisample: msaa_state,
            multiview: None,
            cache: None,
        });

        let mesh_point_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("bennu_preview.model3d.mesh_point"),
            layout: Some(&textured_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_mesh"),
                buffers: &[vertex_buffer_layout.clone()],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_mesh"),
                targets: &[Some(wgpu::ColorTargetState {
                    format: offscreen_format,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            }),
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::PointList,
                ..wgpu::PrimitiveState::default()
            },
            depth_stencil: Some(mesh_depth_state),
            multisample: msaa_state,
            multiview: None,
            cache: None,
        });

        let wire_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("bennu_preview.model3d.wire"),
            layout: Some(&uniform_only_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_wire"),
                buffers: &[vertex_buffer_layout],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_wire"),
                targets: &[Some(wgpu::ColorTargetState {
                    format: offscreen_format,
                    blend: Some(wgpu::BlendState::ALPHA_BLENDING),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            }),
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::LineList,
                ..wgpu::PrimitiveState::default()
            },
            depth_stencil: Some(wgpu::DepthStencilState {
                format: wgpu::TextureFormat::Depth32Float,
                depth_write_enabled: false,
                depth_compare: wgpu::CompareFunction::LessEqual,
                stencil: wgpu::StencilState::default(),
                bias: wgpu::DepthBiasState::default(),
            }),
            multisample: msaa_state,
            multiview: None,
            cache: None,
        });

        let grid_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("bennu_preview.model3d.grid"),
            layout: Some(&uniform_only_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_grid"),
                buffers: &[],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_grid"),
                targets: &[Some(wgpu::ColorTargetState {
                    format: offscreen_format,
                    blend: Some(wgpu::BlendState::ALPHA_BLENDING),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            }),
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::TriangleList,
                cull_mode: None,
                ..wgpu::PrimitiveState::default()
            },
            depth_stencil: Some(wgpu::DepthStencilState {
                format: wgpu::TextureFormat::Depth32Float,
                depth_write_enabled: false,
                depth_compare: wgpu::CompareFunction::Less,
                stencil: wgpu::StencilState::default(),
                bias: wgpu::DepthBiasState::default(),
            }),
            multisample: msaa_state,
            multiview: None,
            cache: None,
        });

        let blit_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("bennu_preview.model3d.blit"),
            layout: Some(&textured_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_fullscreen"),
                buffers: &[],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_blit"),
                targets: &[Some(wgpu::ColorTargetState {
                    format,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview: None,
            cache: None,
        });

        let repeat_sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("bennu_preview.model3d.repeat_sampler"),
            address_mode_u: wgpu::AddressMode::Repeat,
            address_mode_v: wgpu::AddressMode::Repeat,
            address_mode_w: wgpu::AddressMode::Repeat,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            mipmap_filter: wgpu::FilterMode::Nearest,
            ..wgpu::SamplerDescriptor::default()
        });

        let clamp_sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("bennu_preview.model3d.clamp_sampler"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            address_mode_w: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            mipmap_filter: wgpu::FilterMode::Nearest,
            ..wgpu::SamplerDescriptor::default()
        });

        let white_texture_bind_group = create_rgba_texture_bind_group(
            device,
            queue,
            &texture_bind_layout,
            &repeat_sampler,
            1,
            1,
            &[255, 255, 255, 255],
            wgpu::TextureFormat::Rgba8UnormSrgb,
        );

        let uniform_buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("bennu_preview.model3d.uniforms"),
            size: std::mem::size_of::<Uniforms>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });

        let uniform_bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("bennu_preview.model3d.uniform_bind_group"),
            layout: &uniform_bind_layout,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: uniform_buffer.as_entire_binding(),
            }],
        });

        Self {
            backdrop_pipeline,
            mesh_tri_pipeline,
            mesh_point_pipeline,
            wire_pipeline,
            grid_pipeline,
            blit_pipeline,
            texture_bind_layout,
            repeat_sampler,
            clamp_sampler,
            white_texture_bind_group,
            uniform_buffer,
            uniform_bind_group,
            target_is_srgb: format.is_srgb(),
            offscreen: None,
            gpu_scene: None,
            used_since_trim: false,
            idle_trims: 0,
        }
    }

    fn trim(&mut self) {
        if self.used_since_trim {
            self.idle_trims = 0;
        } else {
            self.idle_trims += 1;
            if self.idle_trims >= IDLE_TRIMS_BEFORE_RELEASE {
                self.gpu_scene = None;
                self.offscreen = None;
            }
        }
        self.used_since_trim = false;
    }
}

impl Model3dPipeline {
    fn prepare(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        primitive: &Model3dPrimitive,
        bounds: &Rectangle,
        viewport: &Viewport,
    ) {
        self.used_since_trim = true;

        let scale = viewport.scale_factor();
        let max_dim = device.limits().max_texture_dimension_2d.min(4096);
        let phys_w = ((bounds.width * scale).round() as u32).clamp(1, max_dim);
        let phys_h = ((bounds.height * scale).round() as u32).clamp(1, max_dim);

        self.ensure_offscreen(device, phys_w, phys_h);
        self.ensure_scene(device, queue, &primitive.scene);

        // 仅当选择线框或线框叠加模式时才按需构建边索引缓冲
        let needs_wire = matches!(
            primitive.camera.render_mode,
            Model3dRenderMode::Wireframe | Model3dRenderMode::ShadedWireframe
        );
        if needs_wire {
            if let Some(gpu_scene) = &mut self.gpu_scene {
                if !gpu_scene.is_point_cloud && gpu_scene.wire_index_buffer.is_none() {
                    build_wire_buffer(device, gpu_scene, &primitive.scene);
                }
            }
        }

        let aspect = (phys_w as f32 / phys_h as f32).max(0.1);
        let uniforms = build_uniforms(
            &primitive.scene,
            &primitive.camera,
            primitive.theme,
            aspect,
            self.target_is_srgb,
        );
        queue.write_buffer(&self.uniform_buffer, 0, bytemuck::bytes_of(&uniforms));
    }

    fn render(
        &self,
        primitive: &Model3dPrimitive,
        encoder: &mut wgpu::CommandEncoder,
        target: &wgpu::TextureView,
        clip_bounds: &Rectangle<u32>,
    ) {
        if clip_bounds.width == 0 || clip_bounds.height == 0 {
            return;
        }
        let Some(offscreen) = &self.offscreen else {
            return;
        };

        // Pass 1：4× MSAA 离屏工作室 PBR 渲染 -> 解析到 1× resolved_color_view
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("bennu_preview.model3d.msaa_pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &offscreen.msaa_color_view,
                    depth_slice: None,
                    resolve_target: Some(&offscreen.resolved_color_view),
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                        store: wgpu::StoreOp::Discard,
                    },
                })],
                depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                    view: &offscreen.msaa_depth_view,
                    depth_ops: Some(wgpu::Operations {
                        load: wgpu::LoadOp::Clear(1.0),
                        store: wgpu::StoreOp::Discard,
                    }),
                    stencil_ops: None,
                }),
                timestamp_writes: None,
                occlusion_query_set: None,
            });

            // 1. 工作室渐变背景
            pass.set_pipeline(&self.backdrop_pipeline);
            pass.set_bind_group(0, &self.uniform_bind_group, &[]);
            pass.draw(0..3, 0..1);

            // 2. 3D 几何体
            if let Some(gpu_scene) = &self.gpu_scene {
                if gpu_scene.scene_id == primitive.scene.id && gpu_scene.vertex_count > 0 {
                    if gpu_scene.is_point_cloud {
                        pass.set_pipeline(&self.mesh_point_pipeline);
                        pass.set_bind_group(0, &self.uniform_bind_group, &[]);
                        pass.set_bind_group(1, &self.white_texture_bind_group, &[]);
                        pass.set_vertex_buffer(0, gpu_scene.vertex_buffer.slice(..));
                        pass.draw(0..gpu_scene.vertex_count, 0..1);
                    } else {
                        let mode = primitive.camera.render_mode;
                        let draw_solid = matches!(
                            mode,
                            Model3dRenderMode::Shaded
                                | Model3dRenderMode::ShadedWireframe
                                | Model3dRenderMode::Normals
                        );
                        if draw_solid {
                            if let Some(index_buffer) = &gpu_scene.index_buffer {
                                pass.set_pipeline(&self.mesh_tri_pipeline);
                                pass.set_bind_group(0, &self.uniform_bind_group, &[]);
                                pass.set_vertex_buffer(0, gpu_scene.vertex_buffer.slice(..));
                                pass.set_index_buffer(
                                    index_buffer.slice(..),
                                    wgpu::IndexFormat::Uint32,
                                );
                                for batch in &gpu_scene.batches {
                                    let tex_bg = if batch.texture_id == NO_TEXTURE {
                                        &self.white_texture_bind_group
                                    } else {
                                        gpu_scene
                                            .texture_bind_groups
                                            .get(batch.texture_id as usize)
                                            .unwrap_or(&self.white_texture_bind_group)
                                    };
                                    pass.set_bind_group(1, tex_bg, &[]);
                                    pass.draw_indexed(
                                        batch.index_offset..(batch.index_offset + batch.index_count),
                                        0,
                                        0..1,
                                    );
                                }
                            }
                        }

                        let draw_wire = matches!(
                            mode,
                            Model3dRenderMode::Wireframe | Model3dRenderMode::ShadedWireframe
                        );
                        if draw_wire {
                            if let Some(wire_ib) = &gpu_scene.wire_index_buffer {
                                if gpu_scene.wire_index_count > 0 {
                                    pass.set_pipeline(&self.wire_pipeline);
                                    pass.set_bind_group(0, &self.uniform_bind_group, &[]);
                                    pass.set_vertex_buffer(0, gpu_scene.vertex_buffer.slice(..));
                                    pass.set_index_buffer(
                                        wire_ib.slice(..),
                                        wgpu::IndexFormat::Uint32,
                                    );
                                    pass.draw_indexed(0..gpu_scene.wire_index_count, 0, 0..1);
                                }
                            }
                        }
                    }
                }
            }

            // 3. F3D 风格地面参考网格 + 接地阴影（半透明叠加在模型之下/之上按深度裁切）
            pass.set_pipeline(&self.grid_pipeline);
            pass.set_bind_group(0, &self.uniform_bind_group, &[]);
            pass.draw(0..6, 0..1);
        }

        // Pass 2：将解析好的离屏帧 Blit 到 Iced 目标纹理的 clip_bounds 区域
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("bennu_preview.model3d.blit_pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: target,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Load,
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
            });
            pass.set_viewport(
                clip_bounds.x as f32,
                clip_bounds.y as f32,
                clip_bounds.width as f32,
                clip_bounds.height as f32,
                0.0,
                1.0,
            );
            pass.set_scissor_rect(
                clip_bounds.x,
                clip_bounds.y,
                clip_bounds.width,
                clip_bounds.height,
            );
            pass.set_pipeline(&self.blit_pipeline);
            pass.set_bind_group(0, &self.uniform_bind_group, &[]);
            pass.set_bind_group(1, &offscreen.blit_bind_group, &[]);
            pass.draw(0..3, 0..1);
        }
    }

    fn ensure_offscreen(&mut self, device: &wgpu::Device, width: u32, height: u32) {
        if let Some(current) = &self.offscreen {
            if current.width == width && current.height == height {
                return;
            }
        }
        let extent = wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        };
        let msaa_color = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("bennu_preview.model3d.msaa_color"),
            size: extent,
            mip_level_count: 1,
            sample_count: MSAA_SAMPLES,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            view_formats: &[],
        });
        let msaa_depth = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("bennu_preview.model3d.msaa_depth"),
            size: extent,
            mip_level_count: 1,
            sample_count: MSAA_SAMPLES,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Depth32Float,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            view_formats: &[],
        });
        let resolved_color = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("bennu_preview.model3d.resolved_color"),
            size: extent,
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
        });
        let resolved_color_view =
            resolved_color.create_view(&wgpu::TextureViewDescriptor::default());
        let blit_bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("bennu_preview.model3d.blit_bind_group"),
            layout: &self.texture_bind_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&resolved_color_view),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Sampler(&self.clamp_sampler),
                },
            ],
        });

        self.offscreen = Some(OffscreenTarget {
            width,
            height,
            msaa_color_view: msaa_color.create_view(&wgpu::TextureViewDescriptor::default()),
            msaa_depth_view: msaa_depth.create_view(&wgpu::TextureViewDescriptor::default()),
            resolved_color_view,
            blit_bind_group,
        });
    }

    fn ensure_scene(&mut self, device: &wgpu::Device, queue: &wgpu::Queue, scene: &Model3dScene) {
        if let Some(current) = &self.gpu_scene {
            if current.scene_id == scene.id {
                return;
            }
        }
        if scene.vertices.is_empty() {
            self.gpu_scene = None;
            return;
        }

        let max_buf = device.limits().max_buffer_size;
        let vertex_bytes: &[u8] = bytemuck::cast_slice(&scene.vertices);
        if vertex_bytes.len() as u64 > max_buf {
            // 超出当前显卡单缓冲上限时不崩溃，安全跳过
            self.gpu_scene = None;
            return;
        }

        let vertex_buffer = create_buffer_with_data(
            device,
            "bennu_preview.model3d.vertices",
            vertex_bytes,
            wgpu::BufferUsages::VERTEX,
        );

        let (index_buffer, batches) = if !scene.indices.is_empty() {
            let idx_bytes: &[u8] = bytemuck::cast_slice(&scene.indices);
            if idx_bytes.len() as u64 <= max_buf {
                (
                    Some(create_buffer_with_data(
                        device,
                        "bennu_preview.model3d.indices",
                        idx_bytes,
                        wgpu::BufferUsages::INDEX,
                    )),
                    scene.batches.clone(),
                )
            } else {
                (None, Vec::new())
            }
        } else {
            (None, Vec::new())
        };

        let mut texture_bind_groups = Vec::with_capacity(scene.textures.len());
        for tex in &scene.textures {
            texture_bind_groups.push(create_rgba_texture_bind_group(
                device,
                queue,
                &self.texture_bind_layout,
                &self.repeat_sampler,
                tex.width,
                tex.height,
                &tex.rgba,
                wgpu::TextureFormat::Rgba8UnormSrgb,
            ));
        }

        self.gpu_scene = Some(GpuScene {
            scene_id: scene.id,
            vertex_buffer,
            vertex_count: scene.vertices.len() as u32,
            index_buffer,
            batches,
            texture_bind_groups,
            wire_index_buffer: None,
            wire_index_count: 0,
            is_point_cloud: scene.stats.is_point_cloud,
        });
    }
}

fn build_wire_buffer(device: &wgpu::Device, gpu_scene: &mut GpuScene, scene: &Model3dScene) {
    let tri_count = scene.indices.len() / 3;
    if tri_count == 0 {
        return;
    }
    let max_buf = device.limits().max_buffer_size;
    let max_tris_by_cap = (MAX_WIRE_SEGMENTS / 3).max(1);
    let max_tris_by_buf = (max_buf as usize / (6 * 4)).max(1);
    let allowed_tris = max_tris_by_cap.min(max_tris_by_buf);
    let step = (tri_count / allowed_tris).max(1);

    let mut wire_indices = Vec::with_capacity((tri_count / step + 1).min(allowed_tris) * 6);
    for t in (0..tri_count).step_by(step) {
        let base = t * 3;
        let a = scene.indices[base];
        let b = scene.indices[base + 1];
        let c = scene.indices[base + 2];
        wire_indices.extend_from_slice(&[a, b, b, c, c, a]);
    }
    let bytes: &[u8] = bytemuck::cast_slice(&wire_indices);
    if bytes.is_empty() || bytes.len() as u64 > max_buf {
        return;
    }
    gpu_scene.wire_index_buffer = Some(create_buffer_with_data(
        device,
        "bennu_preview.model3d.wire_indices",
        bytes,
        wgpu::BufferUsages::INDEX,
    ));
    gpu_scene.wire_index_count = wire_indices.len() as u32;
}

fn create_buffer_with_data(
    device: &wgpu::Device,
    label: &str,
    data: &[u8],
    usage: wgpu::BufferUsages,
) -> wgpu::Buffer {
    let padded_size = (data.len() as u64 + 3) & !3;
    let buffer = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some(label),
        size: padded_size.max(4),
        usage,
        mapped_at_creation: true,
    });
    {
        let mut view = buffer.slice(..).get_mapped_range_mut();
        view[..data.len()].copy_from_slice(data);
    }
    buffer.unmap();
    buffer
}

#[allow(clippy::too_many_arguments)]
fn create_rgba_texture_bind_group(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    layout: &wgpu::BindGroupLayout,
    sampler: &wgpu::Sampler,
    width: u32,
    height: u32,
    rgba: &[u8],
    format: wgpu::TextureFormat,
) -> wgpu::BindGroup {
    let texture = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("bennu_preview.model3d.material_tex"),
        size: wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    });
    queue.write_texture(
        wgpu::TexelCopyTextureInfo {
            texture: &texture,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        rgba,
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(width * 4),
            rows_per_image: Some(height),
        },
        wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
    );
    let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
    device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("bennu_preview.model3d.material_tex_bg"),
        layout,
        entries: &[
            wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::TextureView(&view),
            },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: wgpu::BindingResource::Sampler(sampler),
            },
        ],
    })
}

fn build_uniforms(
    scene: &Model3dScene,
    camera: &Model3dCamera,
    theme: RenderTheme,
    aspect: f32,
    target_is_srgb: bool,
) -> Uniforms {
    let cp = camera.pitch.cos();
    let sp = camera.pitch.sin();
    let cy = camera.yaw.cos();
    let sy = camera.yaw.sin();

    let target = Vec3::new(camera.pan.x, camera.pan.y, 0.0);
    let eye = target + Vec3::new(cp * sy, sp, cp * cy) * camera.distance;

    let forward = (target - eye).normalize_or_zero();
    let mut right = forward.cross(Vec3::Y);
    if right.length_squared() < 1e-6 {
        right = Vec3::X;
    } else {
        right = right.normalize();
    }
    let up = right.cross(forward).normalize();

    let view = Mat4::look_at_rh(eye, target, up);
    let proj = Mat4::perspective_rh(40.0_f32.to_radians(), aspect, 0.05, 80.0);
    let view_proj = proj * view;

    Uniforms {
        view_proj: view_proj.to_cols_array_2d(),
        eye_pos: [eye.x, eye.y, eye.z, aspect],
        cam_right: [right.x, right.y, right.z, scene.min_y],
        cam_up: [
            up.x,
            up.y,
            up.z,
            if matches!(theme, RenderTheme::Light) {
                1.0
            } else {
                0.0
            },
        ],
        cam_forward: [
            forward.x,
            forward.y,
            forward.z,
            camera.render_mode.shader_mode() as f32,
        ],
        flags: [
            if target_is_srgb { 1.0 } else { 0.0 },
            if camera.show_grid { 1.0 } else { 0.0 },
            if scene.stats.is_point_cloud { 1.0 } else { 0.0 },
            0.0,
        ],
    }
}
