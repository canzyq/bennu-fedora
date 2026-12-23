//! 3D 模型解析（GLB / glTF / OBJ / FBX / PLY）、分类与光栅化渲染单元测试。

use std::io::Write;
use std::path::Path;

use base64::Engine as _;
use flate2::write::ZlibEncoder;
use flate2::Compression;

use super::*;
use crate::preview_config::PreviewExtensionRules;
use crate::preview_loading::{classify_preview_path, PreviewPathKind};

#[test]
fn classifies_all_five_3d_formats_case_insensitively() {
    let rules = PreviewExtensionRules::default_rules();
    for name in [
        "robot.glb",
        "ROBOT.GLB",
        "scene.gltf",
        "mesh.obj",
        "character.fbx",
        "scan.ply",
        "SCAN.PLY",
    ] {
        assert_eq!(
            classify_preview_path(Path::new(name), &rules),
            Some(PreviewPathKind::Model3d),
            "expected Model3d for {name}"
        );
    }
}

#[test]
fn parses_and_renders_glb_binary_container() {
    // 构造标准 glTF 2.0 GLB：1 个三角形 + 材质 baseColorFactor + 节点平移
    let mut bin = Vec::new();
    let verts: [[f32; 3]; 3] = [[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]];
    for v in verts {
        for c in v {
            bin.extend_from_slice(&c.to_le_bytes());
        }
    }
    let idx_offset = bin.len();
    for i in [0u16, 1, 2] {
        bin.extend_from_slice(&i.to_le_bytes());
    }
    while bin.len() % 4 != 0 {
        bin.push(0);
    }

    let json = serde_json::json!({
        "asset": { "version": "2.0" },
        "scene": 0,
        "scenes": [{ "nodes": [0] }],
        "nodes": [{ "mesh": 0, "translation": [2.0, 0.0, 0.0] }],
        "meshes": [{
            "primitives": [{
                "attributes": { "POSITION": 0 },
                "indices": 1,
                "material": 0
            }]
        }],
        "materials": [{
            "pbrMetallicRoughness": { "baseColorFactor": [0.9, 0.2, 0.2, 1.0] }
        }],
        "accessors": [
            { "bufferView": 0, "componentType": 5126, "count": 3, "type": "VEC3" },
            { "bufferView": 1, "componentType": 5123, "count": 3, "type": "SCALAR" }
        ],
        "bufferViews": [
            { "buffer": 0, "byteOffset": 0, "byteLength": 36 },
            { "buffer": 0, "byteOffset": idx_offset, "byteLength": 6 }
        ],
        "buffers": [{ "byteLength": bin.len() }]
    });
    let mut json_bytes = serde_json::to_vec(&json).unwrap();
    while json_bytes.len() % 4 != 0 {
        json_bytes.push(b' ');
    }

    let total_len = (12 + 8 + json_bytes.len() + 8 + bin.len()) as u32;
    let mut glb = Vec::with_capacity(total_len as usize);
    glb.extend_from_slice(&0x4654_6C67u32.to_le_bytes());
    glb.extend_from_slice(&2u32.to_le_bytes());
    glb.extend_from_slice(&total_len.to_le_bytes());
    glb.extend_from_slice(&(json_bytes.len() as u32).to_le_bytes());
    glb.extend_from_slice(&0x4E4F_534Au32.to_le_bytes());
    glb.extend_from_slice(&json_bytes);
    glb.extend_from_slice(&(bin.len() as u32).to_le_bytes());
    glb.extend_from_slice(&0x004E_4942u32.to_le_bytes());
    glb.extend_from_slice(&bin);

    let scene = parse_model3d(Path::new("tri.glb"), Model3dFormat::Glb, &glb).unwrap();
    assert_eq!(scene.format, Model3dFormat::Glb);
    assert_eq!(scene.stats.vertices, 3);
    assert_eq!(scene.stats.triangles, 1);
    assert_eq!(scene.stats.materials, 1);
    assert!((scene.vertices[0].color[0] - 0.9).abs() < 1e-4);

    // 验证 4 种渲染模式均能正常输出图像
    let mut camera = Model3dCamera::default();
    for mode in Model3dRenderMode::ALL {
        camera.render_mode = mode;
        let _handle = render_scene(&scene, &camera, RenderQuality::Interactive, RenderTheme::Dark);
    }
}

#[test]
fn parses_gltf_with_embedded_data_uri() {
    let mut bin = Vec::new();
    for v in [[0.0f32, 0.0, 0.0], [1.0, 0.0, 0.0], [0.5, 1.0, 0.5]] {
        for c in v {
            bin.extend_from_slice(&c.to_le_bytes());
        }
    }
    let b64 = base64::engine::general_purpose::STANDARD.encode(&bin);
    let uri = format!("data:application/octet-stream;base64,{b64}");
    let json = serde_json::json!({
        "asset": { "version": "2.0" },
        "meshes": [{ "primitives": [{ "attributes": { "POSITION": 0 } }] }],
        "accessors": [{ "bufferView": 0, "componentType": 5126, "count": 3, "type": "VEC3" }],
        "bufferViews": [{ "buffer": 0, "byteOffset": 0, "byteLength": bin.len() }],
        "buffers": [{ "uri": uri, "byteLength": bin.len() }]
    });
    let bytes = serde_json::to_vec(&json).unwrap();
    let scene = parse_model3d(Path::new("tri.gltf"), Model3dFormat::Gltf, &bytes).unwrap();
    assert_eq!(scene.stats.vertices, 3);
    assert_eq!(scene.stats.triangles, 1);
}

#[test]
fn parses_obj_with_quads_negative_indices_and_mtl() {
    let dir = tempfile::tempdir().unwrap();
    let mtl_path = dir.path().join("cube.mtl");
    std::fs::write(&mtl_path, "newmtl Red\nKd 0.8 0.1 0.1\n").unwrap();

    let obj_src = "\
mtllib cube.mtl
o Quad
usemtl Red
v 0 0 0
v 1 0 0
v 1 1 0
v 0 1 0
f -4 -3 -2 -1
";
    let obj_path = dir.path().join("cube.obj");
    std::fs::write(&obj_path, obj_src).unwrap();

    let scene = parse_model3d(&obj_path, Model3dFormat::Obj, obj_src.as_bytes()).unwrap();
    assert_eq!(scene.stats.vertices, 4);
    // 1 个四边形拆成 2 个三角形
    assert_eq!(scene.stats.triangles, 2);
    assert_eq!(scene.stats.materials, 1);
    assert!((scene.vertices[0].color[0] - 0.8).abs() < 1e-4);
}

#[test]
fn parses_ply_ascii_binary_and_point_cloud() {
    // 1) ASCII 带面网格
    let ascii_ply = "\
ply
format ascii 1.0
element vertex 4
property float x
property float y
property float z
property uchar red
property uchar green
property uchar blue
element face 1
property list uchar int vertex_indices
end_header
0 0 0 255 0 0
1 0 0 0 255 0
1 1 0 0 0 255
0 1 0 255 255 0
4 0 1 2 3
";
    let s1 = parse_model3d(Path::new("a.ply"), Model3dFormat::Ply, ascii_ply.as_bytes()).unwrap();
    assert_eq!(s1.stats.vertices, 4);
    assert_eq!(s1.stats.triangles, 2);
    assert!(!s1.stats.is_point_cloud);

    // 2) Binary Little-Endian 无面点云
    let header = "\
ply
format binary_little_endian 1.0
element vertex 2
property float x
property float y
property float z
end_header
";
    let mut bin_ply = header.as_bytes().to_vec();
    for f in [0.0f32, 0.0, 0.0, 1.0, 2.0, 3.0] {
        bin_ply.extend_from_slice(&f.to_le_bytes());
    }
    let s2 = parse_model3d(Path::new("cloud.ply"), Model3dFormat::Ply, &bin_ply).unwrap();
    assert_eq!(s2.stats.vertices, 2);
    assert_eq!(s2.stats.triangles, 0);
    assert!(s2.stats.is_point_cloud);
    let _img = render_scene(&s2, &Model3dCamera::default(), RenderQuality::Idle, RenderTheme::Dark);
}

#[test]
fn parses_ascii_and_binary_zlib_fbx() {
    // 1) ASCII FBX
    let ascii_fbx = "\
; FBX 7.4.0 project file
Objects:  {
    Geometry: 100, \"Geometry::\", \"Mesh\" {
        Vertices: *12 {
            a: 0,0,0, 1,0,0, 1,1,0, 0,1,0
        }
        PolygonVertexIndex: *4 {
            a: 0,1,2,-4
        }
    }
    Model: 200, \"Model::Quad\", \"Mesh\" {
        Properties70:  {
            P: \"Lcl Translation\", \"Lcl Translation\", \"\", \"A\", 1, 2, 3
        }
    }
    Material: 300, \"Material::Blue\", \"\" {
        Properties70:  {
            P: \"DiffuseColor\", \"Color\", \"\", \"A\", 0.1, 0.3, 0.9
        }
    }
}
Connections:  {
    C: \"OO\", 100, 200
    C: \"OO\", 300, 200
}
";
    let sa = parse_model3d(Path::new("a.fbx"), Model3dFormat::Fbx, ascii_fbx.as_bytes()).unwrap();
    assert_eq!(sa.stats.triangles, 2);
    assert_eq!(sa.stats.materials, 1);
    assert!((sa.vertices[0].color[2] - 0.9).abs() < 1e-4);

    // 2) Binary FBX v7.4（含 zlib 压缩顶点数组）
    let fbx_bin = build_minimal_binary_fbx();
    let sb = parse_model3d(Path::new("b.fbx"), Model3dFormat::Fbx, &fbx_bin).unwrap();
    assert_eq!(sb.stats.triangles, 1);
    assert_eq!(sb.stats.vertices, 3);
}

#[test]
fn rejects_corrupt_or_oversized_inputs_without_panicking() {
    assert!(parse_model3d(Path::new("bad.glb"), Model3dFormat::Glb, b"not a glb").is_err());
    assert!(parse_model3d(Path::new("bad.gltf"), Model3dFormat::Gltf, b"{invalid").is_err());
    assert!(parse_model3d(Path::new("bad.obj"), Model3dFormat::Obj, b"# empty").is_err());
    assert!(parse_model3d(Path::new("bad.ply"), Model3dFormat::Ply, b"ply\nformat ascii 1.0\nelement vertex 999999999\nend_header\n").is_err());
    assert!(parse_model3d(Path::new("bad.fbx"), Model3dFormat::Fbx, b"garbage").is_err());
}

#[test]
fn reports_draco_compression_clearly_and_handles_zero_quaternion() {
    let draco_json = serde_json::json!({
        "asset": { "version": "2.0" },
        "extensionsRequired": ["KHR_draco_mesh_compression"],
        "meshes": [{
            "primitives": [{
                "attributes": { "POSITION": 0 },
                "extensions": { "KHR_draco_mesh_compression": { "bufferView": 0 } }
            }]
        }],
        "accessors": [{ "componentType": 5126, "count": 3, "type": "VEC3" }]
    });
    let err = parse_model3d(
        Path::new("draco.gltf"),
        Model3dFormat::Gltf,
        &serde_json::to_vec(&draco_json).unwrap(),
    )
    .unwrap_err();
    assert!(err.contains("Draco"), "unexpected error: {err}");

    // 零四元数不应产生 NaN
    let mut bin = Vec::new();
    for v in [[0.0f32, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]] {
        for c in v {
            bin.extend_from_slice(&c.to_le_bytes());
        }
    }
    let uri = format!(
        "data:application/octet-stream;base64,{}",
        base64::engine::general_purpose::STANDARD.encode(&bin)
    );
    let zero_q = serde_json::json!({
        "asset": { "version": "2.0" },
        "scene": 0,
        "scenes": [{ "nodes": [0] }],
        "nodes": [{ "mesh": 0, "rotation": [0.0, 0.0, 0.0, 0.0] }],
        "meshes": [{ "primitives": [{ "attributes": { "POSITION": 0 } }] }],
        "accessors": [{ "bufferView": 0, "componentType": 5126, "count": 3, "type": "VEC3" }],
        "bufferViews": [{ "buffer": 0, "byteOffset": 0, "byteLength": bin.len() }],
        "buffers": [{ "uri": uri, "byteLength": bin.len() }]
    });
    let scene = parse_model3d(
        Path::new("zeroq.gltf"),
        Model3dFormat::Gltf,
        &serde_json::to_vec(&zero_q).unwrap(),
    )
    .unwrap();
    assert_eq!(scene.stats.triangles, 1);
}

#[test]
fn model3d_loading_shows_spinner_immediately_without_500ms_blank_delay() {
    use crate::image_preview_viewport::ImagePreviewViewport;
    use crate::preview::{ImageView, PreviewState};
    use crate::preview_reveal::RevealPhase;

    let vp = ImagePreviewViewport::default();
    let img_view = ImageView {
        viewport: &vp,
        display_scale: 1.0,
        info: None,
        loading_backdrop: None,
        zoom_detail: crate::zoom_tiles::ZoomDetail::None,
    };

    assert_eq!(
        RevealPhase::of(&PreviewState::Loading("mesh.glb".into()), &img_view),
        RevealPhase::Content
    );
    assert_eq!(
        RevealPhase::of(&PreviewState::Loading("notes.txt".into()), &img_view),
        RevealPhase::Waiting
    );
}

#[test]
fn model3d_wgsl_shader_parses_and_validates() {
    let source = include_str!("model3d.wgsl");
    let module = naga::front::wgsl::parse_str(source)
        .unwrap_or_else(|error| panic!("{}", error.emit_to_string(source)));
    naga::valid::Validator::new(
        naga::valid::ValidationFlags::all(),
        naga::valid::Capabilities::empty(),
    )
    .validate(&module)
    .unwrap_or_else(|error| panic!("{error:?}"));
}

#[test]
fn high_poly_models_preserve_all_triangles_without_striping() {
    let mut builder = SceneBuilder::new(Model3dFormat::Glb);
    for i in 0..1000 {
        let f = i as f32 * 0.01;
        builder
            .push_vertex(
                glam::Vec3::new(f, (f * 3.0).sin(), (f * 2.0).cos()),
                Some(glam::Vec3::Y),
                DEFAULT_BASE_COLOR,
                [0.0, 0.0],
            )
            .unwrap();
    }
    // 推送 900,000 个三角面，GPU 路径必须 100% 完整保留，不再做 step_by 抽条导致外壳间隔镂空
    for i in 0..900_000u32 {
        let a = i % 998;
        let b = a + 1;
        let c = a + 2;
        builder.push_triangle(a, b, c, NO_TEXTURE).unwrap();
    }
    let scene = builder.finish().unwrap();
    assert_eq!(scene.stats.triangles, 900_000);
    assert_eq!(scene.indices.len(), 900_000 * 3);
    // 验证软件兜底体素聚类路径同样可以安全渲染高模不崩溃
    let _handle = render_scene(
        &scene,
        &Model3dCamera::default(),
        RenderQuality::Interactive,
        RenderTheme::Dark,
    );
}

fn build_minimal_binary_fbx() -> Vec<u8> {
    fn encode_node(name: &str, props: &[u8], num_props: u32, children: &[u8], base_offset: usize) -> Vec<u8> {
        let has_children = !children.is_empty();
        let null_len = if has_children { 13 } else { 0 };
        let end_offset = (base_offset + 13 + name.len() + props.len() + children.len() + null_len) as u32;
        let mut out = Vec::new();
        out.extend_from_slice(&end_offset.to_le_bytes());
        out.extend_from_slice(&num_props.to_le_bytes());
        out.extend_from_slice(&(props.len() as u32).to_le_bytes());
        out.push(name.len() as u8);
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(props);
        out.extend_from_slice(children);
        if has_children {
            out.extend_from_slice(&[0u8; 13]);
        }
        out
    }

    fn zlib_compress(raw: &[u8]) -> Vec<u8> {
        let mut enc = ZlibEncoder::new(Vec::new(), Compression::default());
        enc.write_all(raw).unwrap();
        enc.finish().unwrap()
    }

    let mut out = Vec::new();
    out.extend_from_slice(b"Kaydara FBX Binary  \0\x1a\0");
    out.extend_from_slice(&7400u32.to_le_bytes()); // v7.4 (32-bit offsets)

    // Objects(27) -> Geometry(27 + 13 + 7 = 47) -> Vertices / PolygonVertexIndex
    let objects_start = out.len();
    let geom_start = objects_start + 13 + "Objects".len();

    let mut geom_id_prop = vec![b'L'];
    geom_id_prop.extend_from_slice(&42i64.to_le_bytes());

    let verts_start = geom_start + 13 + "Geometry".len() + geom_id_prop.len();
    let mut raw_v = Vec::new();
    for f in [0.0f64, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0] {
        raw_v.extend_from_slice(&f.to_le_bytes());
    }
    let comp_v = zlib_compress(&raw_v);
    let mut v_prop = vec![b'd'];
    v_prop.extend_from_slice(&9u32.to_le_bytes());
    v_prop.extend_from_slice(&1u32.to_le_bytes()); // zlib compressed
    v_prop.extend_from_slice(&(comp_v.len() as u32).to_le_bytes());
    v_prop.extend_from_slice(&comp_v);
    let verts_node = encode_node("Vertices", &v_prop, 1, &[], verts_start);

    let idx_start = verts_start + verts_node.len();
    let mut i_prop = vec![b'i'];
    i_prop.extend_from_slice(&3u32.to_le_bytes());
    i_prop.extend_from_slice(&0u32.to_le_bytes()); // uncompressed
    i_prop.extend_from_slice(&12u32.to_le_bytes());
    for v in [0i32, 1, !2i32] {
        i_prop.extend_from_slice(&v.to_le_bytes());
    }
    let idx_node = encode_node("PolygonVertexIndex", &i_prop, 1, &[], idx_start);

    let mut geom_children = Vec::new();
    geom_children.extend_from_slice(&verts_node);
    geom_children.extend_from_slice(&idx_node);
    let geom_node = encode_node("Geometry", &geom_id_prop, 1, &geom_children, geom_start);

    let objects_node = encode_node("Objects", &[], 0, &geom_node, objects_start);
    out.extend_from_slice(&objects_node);
    out.extend_from_slice(&[0u8; 13]); // EOF null record
    out
}
