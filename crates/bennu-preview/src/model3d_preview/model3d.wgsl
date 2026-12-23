// F3D 风格工作室 PBR 3D 预览着色器（wgpu / WGSL）
// 包含：工作室渐变背景、Cook-Torrance GGX PBR + 程序化工作室 HDRI 反射 + ACES 色调映射、
// 线框/线框叠加、fwidth 抗锯齿地面网格与柔和接触阴影、以及目标表面 sRGB 适配。

struct Uniforms {
    view_proj: mat4x4<f32>,
    eye_pos: vec4<f32>,     // xyz = 相机世界位置, w = 宽高比
    cam_right: vec4<f32>,   // xyz = 相机右方向, w = 模型归一化底部 min_y
    cam_up: vec4<f32>,      // xyz = 相机上方向, w = 主题 (0.0 = 深色, 1.0 = 浅色)
    cam_forward: vec4<f32>, // xyz = 相机前方向, w = 渲染模式 (0=Shaded, 1=WireOverlay, 2=Wireframe, 3=Normals)
    flags: vec4<f32>,       // x = target_is_srgb, y = show_grid, z = is_point_cloud, w = 0.0
};

@group(0) @binding(0) var<uniform> u: Uniforms;
@group(1) @binding(0) var color_tex: texture_2d<f32>;
@group(1) @binding(1) var color_sampler: sampler;

const PI: f32 = 3.14159265359;

// -----------------------------------------------------------------------------
// 颜色空间与色调映射工具
// -----------------------------------------------------------------------------

fn linear_to_srgb_channel(c: f32) -> f32 {
    let clamped = clamp(c, 0.0, 1.0);
    if clamped <= 0.0031308 {
        return clamped * 12.92;
    }
    return 1.055 * pow(clamped, 1.0 / 2.4) - 0.055;
}

fn linear_to_srgb(rgb: vec3<f32>) -> vec3<f32> {
    return vec3<f32>(
        linear_to_srgb_channel(rgb.r),
        linear_to_srgb_channel(rgb.g),
        linear_to_srgb_channel(rgb.b),
    );
}

fn srgb_to_linear_channel(c: f32) -> f32 {
    let clamped = clamp(c, 0.0, 1.0);
    if clamped <= 0.04045 {
        return clamped / 12.92;
    }
    return pow((clamped + 0.055) / 1.055, 2.4);
}

fn srgb_to_linear(rgb: vec3<f32>) -> vec3<f32> {
    return vec3<f32>(
        srgb_to_linear_channel(rgb.r),
        srgb_to_linear_channel(rgb.g),
        srgb_to_linear_channel(rgb.b),
    );
}

fn aces_filmic(x: vec3<f32>) -> vec3<f32> {
    let a = 2.51;
    let b = 0.03;
    let c = 2.43;
    let d = 0.59;
    let e = 0.14;
    return clamp((x * (a * x + b)) / (x * (c * x + d) + e), vec3<f32>(0.0), vec3<f32>(1.0));
}

// -----------------------------------------------------------------------------
// Pass 1a：F3D 工作室径向 + 垂直柔和渐变背景
// -----------------------------------------------------------------------------

struct FullscreenOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@vertex
fn vs_fullscreen(@builtin(vertex_index) idx: u32) -> FullscreenOut {
    // 覆盖 [-1, 1] 的单个大三角形，uv 覆盖 [0, 1]（左上角为 (0, 0)）
    var positions = array<vec2<f32>, 3>(
        vec2<f32>(-1.0, -1.0),
        vec2<f32>(3.0, -1.0),
        vec2<f32>(-1.0, 3.0),
    );
    let p = positions[idx];
    var out: FullscreenOut;
    out.pos = vec4<f32>(p, 0.9999, 1.0);
    out.uv = vec2<f32>(p.x * 0.5 + 0.5, 0.5 - p.y * 0.5);
    return out;
}

@fragment
fn fs_backdrop(in: FullscreenOut) -> @location(0) vec4<f32> {
    let centered = (in.uv - vec2<f32>(0.5, 0.46)) * vec2<f32>(1.25, 1.0);
    let radial = clamp(length(centered) * 1.15, 0.0, 1.0);
    let vertical = clamp(in.uv.y, 0.0, 1.0);

    var rgb: vec3<f32>;
    if u.cam_up.w > 0.5 {
        // 浅色工作室：柔和银白摄影棚背景
        let center_col = vec3<f32>(0.945, 0.955, 0.972);
        let edge_col = vec3<f32>(0.825, 0.850, 0.890);
        let floor_tint = vec3<f32>(0.875, 0.892, 0.922);
        rgb = mix(center_col, edge_col, radial * radial);
        rgb = mix(rgb, floor_tint, smoothstep(0.65, 1.0, vertical) * 0.35);
    } else {
        // 深色 F3D 工作室：中性深石板灰中心微光，边缘沉稳收暗
        let center_col = vec3<f32>(0.185, 0.205, 0.242);
        let edge_col = vec3<f32>(0.088, 0.098, 0.118);
        let top_glow = vec3<f32>(0.220, 0.245, 0.290);
        rgb = mix(center_col, edge_col, pow(radial, 1.35));
        rgb = mix(rgb, top_glow, (1.0 - smoothstep(0.0, 0.55, vertical)) * 0.18);
    }
    return vec4<f32>(rgb, 1.0);
}

// -----------------------------------------------------------------------------
// Pass 1b：Cook-Torrance GGX PBR + 程序化工作室 HDRI 反射
// -----------------------------------------------------------------------------

struct MeshIn {
    @location(0) position: vec3<f32>,
    @location(1) normal: vec3<f32>,
    @location(2) color: vec3<f32>,
    @location(3) uv: vec2<f32>,
    @location(4) mat_params: vec2<f32>, // x = metallic, y = roughness
};

struct MeshOut {
    @builtin(position) clip_pos: vec4<f32>,
    @location(0) world_pos: vec3<f32>,
    @location(1) world_normal: vec3<f32>,
    @location(2) color: vec3<f32>,
    @location(3) uv: vec2<f32>,
    @location(4) mat_params: vec2<f32>,
};

@vertex
fn vs_mesh(in: MeshIn) -> MeshOut {
    var out: MeshOut;
    out.clip_pos = u.view_proj * vec4<f32>(in.position, 1.0);
    out.world_pos = in.position;
    out.world_normal = in.normal;
    out.color = in.color;
    out.uv = in.uv;
    out.mat_params = in.mat_params;
    return out;
}

fn distribution_ggx(n_dot_h: f32, roughness: f32) -> f32 {
    let a = roughness * roughness;
    let a2 = a * a;
    let denom = n_dot_h * n_dot_h * (a2 - 1.0) + 1.0;
    return a2 / (PI * denom * denom + 1e-6);
}

fn geometry_schlick_ggx(n_dot_v: f32, roughness: f32) -> f32 {
    let r = roughness + 1.0;
    let k = (r * r) * 0.125;
    return n_dot_v / (n_dot_v * (1.0 - k) + k + 1e-6);
}

fn geometry_smith(n_dot_v: f32, n_dot_l: f32, roughness: f32) -> f32 {
    return geometry_schlick_ggx(n_dot_v, roughness) * geometry_schlick_ggx(n_dot_l, roughness);
}

fn fresnel_schlick(cos_theta: f32, f0: vec3<f32>) -> vec3<f32> {
    return f0 + (vec3<f32>(1.0) - f0) * pow(clamp(1.0 - cos_theta, 0.0, 1.0), 5.0);
}

fn fresnel_schlick_roughness(cos_theta: f32, f0: vec3<f32>, roughness: f32) -> vec3<f32> {
    return f0 + (max(vec3<f32>(1.0 - roughness), f0) - f0) * pow(clamp(1.0 - cos_theta, 0.0, 1.0), 5.0);
}

fn eval_direct_light(
    n: vec3<f32>,
    v: vec3<f32>,
    l: vec3<f32>,
    radiance: vec3<f32>,
    albedo: vec3<f32>,
    metallic: f32,
    roughness: f32,
    f0: vec3<f32>,
) -> vec3<f32> {
    let n_dot_l = max(dot(n, l), 0.0);
    if n_dot_l <= 0.0 {
        return vec3<f32>(0.0);
    }
    let h = normalize(v + l);
    let n_dot_v = max(dot(n, v), 0.001);
    let n_dot_h = max(dot(n, h), 0.0);
    let h_dot_v = max(dot(h, v), 0.0);

    let ndf = distribution_ggx(n_dot_h, roughness);
    let g = geometry_smith(n_dot_v, n_dot_l, roughness);
    let f = fresnel_schlick(h_dot_v, f0);

    let spec = (ndf * g * f) / (4.0 * n_dot_v * n_dot_l + 1e-4);
    let kd = (vec3<f32>(1.0) - f) * (1.0 - metallic);
    return (kd * albedo / PI + spec) * radiance * n_dot_l;
}

/// 程序化 F3D 摄影棚 HDRI 环境反射（顶置柔光箱 + 左右反光板 + 地平线光带 + 地面漫反射）
fn sample_studio_env(dir: vec3<f32>, roughness: f32, is_light_theme: bool) -> vec3<f32> {
    let d = normalize(dir);
    let y = d.y;

    // 摄影棚穹顶基底色
    let sky_zenith = select(vec3<f32>(0.24, 0.28, 0.36), vec3<f32>(0.42, 0.47, 0.56), is_light_theme);
    let horizon = select(vec3<f32>(0.32, 0.34, 0.38), vec3<f32>(0.58, 0.60, 0.64), is_light_theme);
    let ground = select(vec3<f32>(0.09, 0.10, 0.12), vec3<f32>(0.24, 0.25, 0.28), is_light_theme);

    var env = mix(horizon, sky_zenith, smoothstep(0.0, 0.8, max(y, 0.0)));
    env = mix(env, ground, smoothstep(0.0, 0.55, max(-y, 0.0)));

    // 粗糙度越大，柔光箱高光瓣越宽越柔和
    let sharpness = mix(28.0, 2.2, roughness * roughness);

    // 1. 顶部主柔光箱（微暖白）
    let top_dir = normalize(vec3<f32>(0.15, 0.96, 0.22));
    let top_lobe = pow(max(dot(d, top_dir), 0.0), sharpness * 0.65);
    env += vec3<f32>(1.65, 1.60, 1.52) * top_lobe * mix(1.0, 0.38, roughness);

    // 2. 右前主侧柔光灯箱
    let key_box_dir = normalize(u.cam_right.xyz * 0.68 + u.cam_up.xyz * 0.52 - u.cam_forward.xyz * 0.52);
    let key_lobe = pow(max(dot(d, key_box_dir), 0.0), sharpness);
    env += vec3<f32>(1.90, 1.84, 1.74) * key_lobe * mix(1.0, 0.42, roughness);

    // 3. 左侧冷色补光柔光板
    let fill_box_dir = normalize(-u.cam_right.xyz * 0.80 + u.cam_up.xyz * 0.28 - u.cam_forward.xyz * 0.45);
    let fill_lobe = pow(max(dot(d, fill_box_dir), 0.0), sharpness * 0.7);
    env += vec3<f32>(0.78, 0.92, 1.18) * fill_lobe * mix(0.85, 0.35, roughness);

    // 4. 摄影棚环绕地平线反射带（赋予金属/光滑曲面立体质感）
    let horizon_band = exp(-abs(y - 0.06) * mix(16.0, 3.0, roughness));
    env += vec3<f32>(0.36, 0.39, 0.44) * horizon_band * mix(0.85, 0.30, roughness);

    return env;
}

@fragment
fn fs_mesh(in: MeshOut, @builtin(front_facing) front_facing: bool) -> @location(0) vec4<f32> {
    // 始终采样纹理（无贴图批次绑定 1×1 纯白纹理，避免非均匀流采样问题）
    let tex_rgb = textureSample(color_tex, color_sampler, in.uv).rgb;

    var n = normalize(in.world_normal);
    if !front_facing && u.flags.z < 0.5 {
        n = -n;
    }

    let mode = u32(u.cam_forward.w + 0.5);
    if mode == 3u {
        // 法线可视化模式
        return vec4<f32>(n * 0.5 + vec3<f32>(0.5), 1.0);
    }

    // 顶点/材质基础色转换为线性空间再与 sRGB 自动解码后的贴图相乘
    let base_albedo = srgb_to_linear(clamp(in.color, vec3<f32>(0.0), vec3<f32>(1.0))) * tex_rgb;
    let metallic = clamp(in.mat_params.x, 0.0, 1.0);
    let roughness = clamp(in.mat_params.y, 0.06, 1.0);
    let f0 = mix(vec3<f32>(0.04), base_albedo, metallic);

    let v = normalize(u.eye_pos.xyz - in.world_pos);
    let n_dot_v = max(dot(n, v), 0.001);

    // 点云模式使用简洁柔和的自发光 + 轻方向光
    if u.flags.z > 0.5 {
        let key_dir = normalize(u.cam_right.xyz * 0.45 + u.cam_up.xyz * 0.65 - u.cam_forward.xyz * 0.60);
        let ndl = dot(n, key_dir) * 0.35 + 0.65;
        let lit = base_albedo * ndl * 1.15;
        return vec4<f32>(linear_to_srgb(aces_filmic(lit)), 1.0);
    }

    // 相机跟随 3 点摄影棚布光（旋转模型时始终保持清晰立体感）
    let key_dir = normalize(u.cam_right.xyz * 0.58 + u.cam_up.xyz * 0.64 - u.cam_forward.xyz * 0.50);
    let fill_dir = normalize(-u.cam_right.xyz * 0.78 + u.cam_up.xyz * 0.25 - u.cam_forward.xyz * 0.57);
    let rim_dir = normalize(-u.cam_right.xyz * 0.32 + u.cam_up.xyz * 0.72 + u.cam_forward.xyz * 0.62);

    var lo = vec3<f32>(0.0);
    lo += eval_direct_light(n, v, key_dir, vec3<f32>(2.15, 2.08, 1.98), base_albedo, metallic, roughness, f0);
    lo += eval_direct_light(n, v, fill_dir, vec3<f32>(0.68, 0.78, 0.96), base_albedo, metallic, roughness, f0);
    lo += eval_direct_light(n, v, rim_dir, vec3<f32>(0.95, 1.02, 1.15), base_albedo, metallic, roughness, f0);

    // 程序化摄影棚 HDRI IBL（漫反射辐照 + 镜面反射环境光）
    let is_light_theme = u.cam_up.w > 0.5;
    let r_vec = reflect(-v, n);
    let f_ibl = fresnel_schlick_roughness(n_dot_v, f0, roughness);
    let kd_ibl = (vec3<f32>(1.0) - f_ibl) * (1.0 - metallic);

    let irradiance = sample_studio_env(n, 0.95, is_light_theme);
    let prefiltered = sample_studio_env(r_vec, roughness, is_light_theme);

    // 近似 BRDF 环境反射能量项（无需外部 LUT 贴图）
    let env_brdf_scale = clamp(1.0 - roughness * 0.55, 0.28, 1.0);
    let diffuse_ibl = kd_ibl * irradiance * base_albedo * 0.62;
    let spec_ibl = prefiltered * f_ibl * env_brdf_scale * 0.95;

    // 柔和接地 AO（贴近地面且法线朝下的区域自然收暗，增强体量感）
    let height_above_floor = max(in.world_pos.y - u.cam_right.w, 0.0);
    let floor_ao = mix(0.68, 1.0, smoothstep(0.0, 0.42, height_above_floor));
    let hemi_ao = mix(0.80, 1.0, n.y * 0.5 + 0.5);
    let ao = mix(1.0, floor_ao * hemi_ao, 0.75);

    let color_linear = lo + (diffuse_ibl + spec_ibl) * ao;
    let mapped = aces_filmic(color_linear * 0.92);
    return vec4<f32>(linear_to_srgb(mapped), 1.0);
}

// -----------------------------------------------------------------------------
// Pass 1c：线框 / 线框叠加（LineList，零 Z-fighting）
// -----------------------------------------------------------------------------

struct WireOut {
    @builtin(position) clip_pos: vec4<f32>,
    @location(0) world_pos: vec3<f32>,
    @location(1) color: vec3<f32>,
};

@vertex
fn vs_wire(in: MeshIn) -> WireOut {
    var out: WireOut;
    var clip = u.view_proj * vec4<f32>(in.position, 1.0);
    let mode = u32(u.cam_forward.w + 0.5);
    if mode == 1u {
        // 线框叠加模式：在裁剪空间微微拉近深度，彻底消除与三角面的 Z-fighting
        clip.z = max(0.0, clip.z - 0.00055 * clip.w);
    }
    out.clip_pos = clip;
    out.world_pos = in.position;
    out.color = in.color;
    return out;
}

@fragment
fn fs_wire(in: WireOut) -> @location(0) vec4<f32> {
    let mode = u32(u.cam_forward.w + 0.5);
    let is_light_theme = u.cam_up.w > 0.5;
    if mode == 1u {
        // Shaded + Wire Overlay：细腻的技术线框叠加
        if is_light_theme {
            return vec4<f32>(0.08, 0.11, 0.16, 0.34);
        } else {
            return vec4<f32>(0.06, 0.08, 0.12, 0.46);
        }
    }
    // 纯线框模式：带深度雾化对比，前层线条更清晰
    let dist = length(u.eye_pos.xyz - in.world_pos);
    let depth_fade = clamp(1.25 - dist * 0.18, 0.45, 1.0);
    if is_light_theme {
        let base = mix(vec3<f32>(0.18, 0.30, 0.48), in.color * 0.55, 0.25);
        return vec4<f32>(base * depth_fade, 0.88);
    } else {
        let base = mix(vec3<f32>(0.55, 0.74, 0.96), in.color, 0.25);
        return vec4<f32>(base * depth_fade, 0.88);
    }
}

// -----------------------------------------------------------------------------
// Pass 1d：F3D 风格抗锯齿地面网格 + 柔和接地阴影
// -----------------------------------------------------------------------------

struct GridOut {
    @builtin(position) clip_pos: vec4<f32>,
    @location(0) world_xz: vec2<f32>,
};

@vertex
fn vs_grid(@builtin(vertex_index) idx: u32) -> GridOut {
    let extent = 4.2;
    var corners = array<vec2<f32>, 6>(
        vec2<f32>(-extent, -extent),
        vec2<f32>(extent, -extent),
        vec2<f32>(extent, extent),
        vec2<f32>(-extent, -extent),
        vec2<f32>(extent, extent),
        vec2<f32>(-extent, extent),
    );
    let xz = corners[idx];
    let y = u.cam_right.w - 0.0025;
    var out: GridOut;
    out.clip_pos = u.view_proj * vec4<f32>(xz.x, y, xz.y, 1.0);
    out.world_xz = xz;
    return out;
}

fn grid_line_mask(coord: vec2<f32>, spacing: f32, line_width: f32) -> f32 {
    let p = coord / spacing;
    let derivative = max(fwidth(p), vec2<f32>(1e-4));
    let grid = abs(fract(p - 0.5) - 0.5) / derivative;
    let line = min(grid.x, grid.y);
    return 1.0 - smoothstep(line_width - 0.5, line_width + 0.5, line);
}

@fragment
fn fs_grid(in: GridOut) -> @location(0) vec4<f32> {
    let is_light_theme = u.cam_up.w > 0.5;
    let r = length(in.world_xz);
    let radial_fade = 1.0 - smoothstep(1.3, 3.9, r);

    // 柔和接地阴影（模型正下方自然落影）
    let shadow_strength = exp(-r * r * 2.15) * select(0.42, 0.20, is_light_theme);
    let shadow_col = select(vec3<f32>(0.02, 0.025, 0.035), vec3<f32>(0.18, 0.21, 0.27), is_light_theme);

    if u.flags.y < 0.5 {
        // 即使关闭网格也保留极其克制的柔和接触阴影
        if shadow_strength < 0.005 {
            discard;
        }
        return vec4<f32>(shadow_col, shadow_strength);
    }

    let minor = grid_line_mask(in.world_xz, 0.25, 0.85) * 0.26;
    let major = grid_line_mask(in.world_xz, 1.0, 1.15) * 0.52;

    // X（柔和红）与 Z（柔和蓝）主轴
    let d_xz = max(fwidth(in.world_xz), vec2<f32>(1e-4));
    let x_axis = (1.0 - smoothstep(0.6, 1.6, abs(in.world_xz.y) / d_xz.y)) * 0.72;
    let z_axis = (1.0 - smoothstep(0.6, 1.6, abs(in.world_xz.x) / d_xz.x)) * 0.72;

    let base_line_col = select(vec3<f32>(0.52, 0.57, 0.66), vec3<f32>(0.36, 0.40, 0.48), is_light_theme);
    let x_col = select(vec3<f32>(0.84, 0.34, 0.36), vec3<f32>(0.76, 0.24, 0.26), is_light_theme);
    let z_col = select(vec3<f32>(0.34, 0.56, 0.88), vec3<f32>(0.22, 0.44, 0.78), is_light_theme);

    var line_alpha = max(minor, major);
    var line_col = base_line_col;

    if x_axis > line_alpha {
        line_alpha = x_axis;
        line_col = x_col;
    }
    if z_axis > line_alpha {
        line_alpha = z_axis;
        line_col = z_col;
    }

    line_alpha *= radial_fade;

    // 合成接触阴影与网格线
    let total_alpha = clamp(shadow_strength + line_alpha * (1.0 - shadow_strength * 0.5), 0.0, 1.0);
    if total_alpha < 0.004 {
        discard;
    }
    let out_rgb = mix(shadow_col, line_col, clamp(line_alpha / max(total_alpha, 1e-4), 0.0, 1.0));
    return vec4<f32>(out_rgb, total_alpha);
}

// -----------------------------------------------------------------------------
// Pass 2：将 4× MSAA 解析后的离屏结果合成到 Iced 窗口目标表面
// -----------------------------------------------------------------------------

@fragment
fn fs_blit(in: FullscreenOut) -> @location(0) vec4<f32> {
    let srgb = textureSample(color_tex, color_sampler, in.uv).rgb;
    if u.flags.x > 0.5 {
        return vec4<f32>(srgb_to_linear(srgb), 1.0);
    }
    return vec4<f32>(srgb, 1.0);
}
