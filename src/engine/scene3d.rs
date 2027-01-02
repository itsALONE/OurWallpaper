use anyhow::{Context, Result, bail};
use bytemuck::{Pod, Zeroable};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use wgpu::util::DeviceExt;

pub const SCENE3D_WGSL: &str = include_str!("shaders/scene3d.wgsl");
pub const PARALLAX_SCENE_WGSL: &str = include_str!("shaders/parallax_scene.wgsl");

// =========================================================================
// GPU Vertex & Uniform Definitions (strict 16-byte WGSL alignment)
// =========================================================================

#[repr(C)]
#[derive(Debug, Clone, Copy, Pod, Zeroable)]
pub struct Vertex3D {
    pub position: [f32; 3],
    pub normal: [f32; 3],
    pub uv: [f32; 2],
    pub color: [f32; 4],
}

impl Vertex3D {
    pub const LAYOUT: wgpu::VertexBufferLayout<'static> = wgpu::VertexBufferLayout {
        array_stride: std::mem::size_of::<Vertex3D>() as wgpu::BufferAddress,
        step_mode: wgpu::VertexStepMode::Vertex,
        attributes: &[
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
                format: wgpu::VertexFormat::Float32x2,
            },
            wgpu::VertexAttribute {
                offset: 32,
                shader_location: 3,
                format: wgpu::VertexFormat::Float32x4,
            },
        ],
    };
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Pod, Zeroable)]
pub struct FrameUniforms3D {
    pub mvp: [[f32; 4]; 4],
    pub model: [[f32; 4]; 4],
    pub normal_mat: [[f32; 4]; 4],
    pub camera_pos: [f32; 4],
    pub light_dir: [f32; 4],
    pub rim_color_a: [f32; 4],
    pub rim_color_b: [f32; 4],
    pub viewport_params: [f32; 4],
    pub visual_params: [f32; 4],
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Pod, Zeroable)]
pub struct MaterialUniforms3D {
    pub base_color: [f32; 4],
    pub params: [f32; 4],
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Pod, Zeroable)]
pub struct ParallaxUniforms {
    pub screen_size: [f32; 2],
    pub tex_size: [f32; 2],
    pub mouse_offset: [f32; 2],
    pub depth_scale: [f32; 2],
    pub time_bright: [f32; 4],
    pub visual_params: [f32; 4],
}

// =========================================================================
// Minimal Zero-Dependency 3D Math (Column-Major Mat4 for WGSL)
// =========================================================================

fn vec3_add(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] + b[0], a[1] + b[1], a[2] + b[2]]
}

fn vec3_sub(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

fn vec3_dot(a: [f32; 3], b: [f32; 3]) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

fn vec3_cross(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

fn vec3_normalize(v: [f32; 3]) -> [f32; 3] {
    // Small glTF scales and very large face normals can underflow/overflow a raw dot product.
    let scale = v[0].abs().max(v[1].abs()).max(v[2].abs());
    if scale == 0.0 || !v.iter().all(|c| c.is_finite()) {
        return [0.0, 1.0, 0.0];
    }
    let scaled = v.map(|c| c / scale);
    let len = vec3_dot(scaled, scaled).sqrt();
    scaled.map(|c| c / len)
}

fn mat4_identity() -> [[f32; 4]; 4] {
    [
        [1.0, 0.0, 0.0, 0.0],
        [0.0, 1.0, 0.0, 0.0],
        [0.0, 0.0, 1.0, 0.0],
        [0.0, 0.0, 0.0, 1.0],
    ]
}

fn mat4_mul(a: [[f32; 4]; 4], b: [[f32; 4]; 4]) -> [[f32; 4]; 4] {
    let mut out = [[0.0f32; 4]; 4];
    for c in 0..4 {
        for r in 0..4 {
            out[c][r] = a[0][r] * b[c][0]
                + a[1][r] * b[c][1]
                + a[2][r] * b[c][2]
                + a[3][r] * b[c][3];
        }
    }
    out
}

fn mat4_transform_point(m: [[f32; 4]; 4], p: [f32; 3]) -> [f32; 3] {
    [
        m[0][0] * p[0] + m[1][0] * p[1] + m[2][0] * p[2] + m[3][0],
        m[0][1] * p[0] + m[1][1] * p[1] + m[2][1] * p[2] + m[3][1],
        m[0][2] * p[0] + m[1][2] * p[1] + m[2][2] * p[2] + m[3][2],
    ]
}

fn mat4_transform_normal(m: [[f32; 4]; 4], n: [f32; 3]) -> [f32; 3] {
    // Use cofactor (adjugate transpose) of upper 3x3 so non-uniform scales preserve normal orthogonality.
    let c0 = [m[0][0], m[0][1], m[0][2]];
    let c1 = [m[1][0], m[1][1], m[1][2]];
    let c2 = [m[2][0], m[2][1], m[2][2]];
    let n0 = vec3_cross(c1, c2);
    let n1 = vec3_cross(c2, c0);
    let n2 = vec3_cross(c0, c1);
    vec3_normalize([
        n0[0] * n[0] + n1[0] * n[1] + n2[0] * n[2],
        n0[1] * n[0] + n1[1] * n[1] + n2[1] * n[2],
        n0[2] * n[0] + n1[2] * n[1] + n2[2] * n[2],
    ])
}

fn mat4_rot_y(rad: f32) -> [[f32; 4]; 4] {
    let (s, c) = rad.sin_cos();
    [
        [c, 0.0, -s, 0.0],
        [0.0, 1.0, 0.0, 0.0],
        [s, 0.0, c, 0.0],
        [0.0, 0.0, 0.0, 1.0],
    ]
}

fn mat4_rot_x(rad: f32) -> [[f32; 4]; 4] {
    let (s, c) = rad.sin_cos();
    [
        [1.0, 0.0, 0.0, 0.0],
        [0.0, c, s, 0.0],
        [0.0, -s, c, 0.0],
        [0.0, 0.0, 0.0, 1.0],
    ]
}

#[cfg(test)]
fn mat4_rot_z(rad: f32) -> [[f32; 4]; 4] {
    let (s, c) = rad.sin_cos();
    [
        [c, s, 0.0, 0.0],
        [-s, c, 0.0, 0.0],
        [0.0, 0.0, 1.0, 0.0],
        [0.0, 0.0, 0.0, 1.0],
    ]
}

fn mat4_translation(t: [f32; 3]) -> [[f32; 4]; 4] {
    [
        [1.0, 0.0, 0.0, 0.0],
        [0.0, 1.0, 0.0, 0.0],
        [0.0, 0.0, 1.0, 0.0],
        [t[0], t[1], t[2], 1.0],
    ]
}

/// Right-handed perspective projection mapped to WebGPU/wgpu Z in `[0.0, 1.0]`.
fn mat4_perspective_rh_zo(fov_y_rad: f32, aspect: f32, near: f32, far: f32) -> [[f32; 4]; 4] {
    let f = 1.0 / (fov_y_rad * 0.5).tan();
    let nf = 1.0 / (near - far);
    [
        [f / aspect.max(0.01), 0.0, 0.0, 0.0],
        [0.0, f, 0.0, 0.0],
        [0.0, 0.0, far * nf, -1.0],
        [0.0, 0.0, near * far * nf, 0.0],
    ]
}

fn mat4_look_at_rh(eye: [f32; 3], target: [f32; 3], up: [f32; 3]) -> [[f32; 4]; 4] {
    let f = vec3_normalize(vec3_sub(target, eye));
    let s = vec3_normalize(vec3_cross(f, up));
    let u = vec3_cross(s, f);
    [
        [s[0], u[0], -f[0], 0.0],
        [s[1], u[1], -f[1], 0.0],
        [s[2], u[2], -f[2], 0.0],
        [-vec3_dot(s, eye), -vec3_dot(u, eye), vec3_dot(f, eye), 1.0],
    ]
}

// =========================================================================
// CPU 3D Scene Representation (glTF / GLB + Procedural Showcase)
// =========================================================================

#[derive(Debug, Clone)]
pub struct CpuPrimitive {
    pub vertices: Vec<Vertex3D>,
    pub indices: Vec<u32>,
    pub base_color_factor: [f32; 4],
    pub metallic: f32,
    pub roughness: f32,
    pub emissive_strength: f32,
    pub texture_index: Option<usize>,
}

#[derive(Debug, Clone)]
pub struct CpuTexture {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

#[derive(Debug, Clone)]
pub struct CpuScene3D {
    pub primitives: Vec<CpuPrimitive>,
    pub textures: Vec<CpuTexture>,
    pub is_procedural_showcase: bool,
}

impl CpuScene3D {
    /// Compute axis-aligned bounding box `(min, max)` across all primitives.
    pub fn bounding_box(&self) -> ([f32; 3], [f32; 3]) {
        let mut min_p = [f32::INFINITY; 3];
        let mut max_p = [f32::NEG_INFINITY; 3];
        for prim in &self.primitives {
            for v in &prim.vertices {
                for i in 0..3 {
                    let c = v.position[i];
                    if c.is_finite() {
                        min_p[i] = min_p[i].min(c);
                        max_p[i] = max_p[i].max(c);
                    }
                }
            }
        }
        if !(min_p.iter().all(|v| v.is_finite()) && max_p.iter().all(|v| v.is_finite())) {
            return ([-0.5, -0.5, -0.5], [0.5, 0.5, 0.5]);
        }
        (min_p, max_p)
    }

    /// Auto-center the model at `(0, 0, 0)` and uniformly scale so its bounding sphere fits
    /// harmoniously in front of the studio camera (`target_diameter = 1.75`).
    pub fn normalize_bounds(&mut self, target_diameter: f32) {
        let (min_p, max_p) = self.bounding_box();
        // Use f64 intermediates so extreme ±1e38 vertex coords never overflow to Inf/NaN.
        let center = [
            (min_p[0] as f64 + max_p[0] as f64) * 0.5,
            (min_p[1] as f64 + max_p[1] as f64) * 0.5,
            (min_p[2] as f64 + max_p[2] as f64) * 0.5,
        ];
        let ext = [
            (max_p[0] as f64 - min_p[0] as f64).abs(),
            (max_p[1] as f64 - min_p[1] as f64).abs(),
            (max_p[2] as f64 - min_p[2] as f64).abs(),
        ];
        // Finite f32 coordinates, including microscopic models, fit comfortably in f64.
        let max_dim = ext[0].max(ext[1]).max(ext[2]);
        let scale = if max_dim > 0.0 { f64::from(target_diameter) / max_dim } else { 1.0 };

        for prim in &mut self.primitives {
            for v in &mut prim.vertices {
                let px = if v.position[0].is_finite() { v.position[0] as f64 } else { center[0] };
                let py = if v.position[1].is_finite() { v.position[1] as f64 } else { center[1] };
                let pz = if v.position[2].is_finite() { v.position[2] as f64 } else { center[2] };
                v.position = [
                    ((px - center[0]) * scale) as f32,
                    ((py - center[1]) * scale) as f32,
                    ((pz - center[2]) * scale) as f32,
                ];
            }
        }
    }
}

/// Build the built-in **Obsidian Crystal** procedural 3D showcase scene:
/// - Central faceted obsidian double-crown monolith
/// - Luminous inner cyan-violet energy core
/// - 3 beveled metallic orbital gyroscope rings
/// - 14 floating faceted crystal shards
/// - Subtle obsidian studio pedestal ring
#[cfg(test)]
pub fn build_obsidian_crystal_scene() -> CpuScene3D {
    let mut primitives = Vec::new();

    // 1. Central Faceted Obsidian Monolith (10-sided sculpted bipyramid with chamfered waist)
    {
        let mut verts = Vec::new();
        let mut inds = Vec::new();
        let sides = 10usize;
        let apex_top = [0.0f32, 0.86, 0.0];
        let apex_bot = [0.0f32, -0.84, 0.0];

        let ring_upper: Vec<[f32; 3]> = (0..sides)
            .map(|i| {
                let a = (i as f32 / sides as f32) * std::f32::consts::TAU;
                let r = if i % 2 == 0 { 0.34 } else { 0.28 };
                [a.cos() * r, 0.26, a.sin() * r]
            })
            .collect();
        let ring_lower: Vec<[f32; 3]> = (0..sides)
            .map(|i| {
                let a = ((i as f32 + 0.35) / sides as f32) * std::f32::consts::TAU;
                let r = if i % 2 == 0 { 0.31 } else { 0.26 };
                [a.cos() * r, -0.24, a.sin() * r]
            })
            .collect();

        let push_tri = |vs: &mut Vec<Vertex3D>,
                        is: &mut Vec<u32>,
                        p0: [f32; 3],
                        p1: [f32; 3],
                        p2: [f32; 3],
                        col: [f32; 4]| {
            let n = vec3_normalize(vec3_cross(vec3_sub(p1, p0), vec3_sub(p2, p0)));
            let base = vs.len() as u32;
            vs.push(Vertex3D { position: p0, normal: n, uv: [0.0, 0.0], color: col });
            vs.push(Vertex3D { position: p1, normal: n, uv: [1.0, 0.0], color: col });
            vs.push(Vertex3D { position: p2, normal: n, uv: [0.5, 1.0], color: col });
            is.extend_from_slice(&[base, base + 1, base + 2]);
        };

        let facet_dark = [0.16, 0.20, 0.30, 1.0];
        let facet_mid = [0.22, 0.28, 0.42, 1.0];
        for i in 0..sides {
            let next = (i + 1) % sides;
            let col = if i % 2 == 0 { facet_dark } else { facet_mid };
            // Upper crown facet (outward CCW)
            push_tri(&mut verts, &mut inds, apex_top, ring_upper[next], ring_upper[i], col);
            // Mid waist quad split into two sculpted facets
            push_tri(
                &mut verts,
                &mut inds,
                ring_upper[i],
                ring_upper[next],
                ring_lower[i],
                facet_dark,
            );
            push_tri(
                &mut verts,
                &mut inds,
                ring_upper[next],
                ring_lower[next],
                ring_lower[i],
                facet_mid,
            );
            // Lower crown facet
            push_tri(&mut verts, &mut inds, apex_bot, ring_lower[i], ring_lower[next], col);
        }

        primitives.push(CpuPrimitive {
            vertices: verts,
            indices: inds,
            base_color_factor: [0.55, 0.68, 0.92, 1.0],
            metallic: 0.92,
            roughness: 0.14,
            emissive_strength: 0.06,
            texture_index: None,
        });
    }

    // 2. Luminous Inner Energy Prism Ribbons (subtle glowing cyan-violet crystal accents)
    {
        let mut verts = Vec::new();
        let mut inds = Vec::new();
        append_crystal_octahedron(
            &mut verts,
            &mut inds,
            mat4_mul(mat4_rot_y(0.42), mat4_rot_x(0.15)),
            [0.37, 0.42, 0.37],
            [0.24, 0.78, 0.98, 1.0],
        );
        primitives.push(CpuPrimitive {
            vertices: verts,
            indices: inds,
            base_color_factor: [0.22, 0.74, 0.97, 1.0],
            metallic: 0.65,
            roughness: 0.18,
            emissive_strength: 0.42,
            texture_index: None,
        });
    }

    // 3. Three Beveled Metallic Orbital Rings (cyan, indigo, and obsidian-titanium)
    struct RingSpec {
        major_r: f32,
        minor_r: f32,
        rot: [f32; 3],
        col: [f32; 4],
        emissive: f32,
    }
    let ring_specs = [
        RingSpec {
            major_r: 0.76,
            minor_r: 0.017,
            rot: [0.44, 0.15, 0.32],
            col: [0.22, 0.74, 0.97, 1.0],
            emissive: 0.32,
        },
        RingSpec {
            major_r: 0.94,
            minor_r: 0.014,
            rot: [-0.58, 0.35, -0.45],
            col: [0.51, 0.55, 0.97, 1.0],
            emissive: 0.28,
        },
        RingSpec {
            major_r: 1.12,
            minor_r: 0.011,
            rot: [1.12, -0.25, 0.18],
            col: [0.42, 0.56, 0.78, 1.0],
            emissive: 0.12,
        },
    ];
    for spec in ring_specs {
        let mut verts = Vec::new();
        let mut inds = Vec::new();
        let xform = mat4_mul(
            mat4_rot_z(spec.rot[2]),
            mat4_mul(mat4_rot_y(spec.rot[1]), mat4_rot_x(spec.rot[0])),
        );
        append_torus(
            &mut verts,
            &mut inds,
            xform,
            spec.major_r,
            spec.minor_r,
            64,
            12,
            spec.col,
        );
        primitives.push(CpuPrimitive {
            vertices: verts,
            indices: inds,
            base_color_factor: spec.col,
            metallic: 0.94,
            roughness: 0.16,
            emissive_strength: spec.emissive,
            texture_index: None,
        });
    }

    // 4. 14 Floating Faceted Micro-Crystal Shards orbiting the monolith
    {
        let mut verts = Vec::new();
        let mut inds = Vec::new();
        for i in 0..14usize {
            let fi = i as f32;
            let angle = fi * 2.39996; // Golden angle distribution
            let radius = 0.62 + (fi * 1.37).sin().abs() * 0.56;
            let y = ((fi / 13.0) - 0.5) * 1.18 + (fi * 1.9).cos() * 0.14;
            let pos = [angle.cos() * radius, y, angle.sin() * radius];
            let s = 0.045 + (i % 4) as f32 * 0.016;
            let rot = mat4_mul(mat4_rot_y(fi * 0.8), mat4_rot_x(fi * 0.55));
            let xform = mat4_mul(mat4_translation(pos), rot);
            let col = if i % 3 == 0 {
                [0.24, 0.76, 0.98, 1.0]
            } else if i % 3 == 1 {
                [0.54, 0.56, 0.98, 1.0]
            } else {
                [0.32, 0.40, 0.58, 1.0]
            };
            append_crystal_octahedron(&mut verts, &mut inds, xform, [s * 0.68, s * 1.85, s * 0.68], col);
        }
        primitives.push(CpuPrimitive {
            vertices: verts,
            indices: inds,
            base_color_factor: [0.85, 0.92, 1.0, 1.0],
            metallic: 0.88,
            roughness: 0.16,
            emissive_strength: 0.24,
            texture_index: None,
        });
    }

    // 5. Ground Halo Pedestal Ring (anchors 3D cursor parallax depth visually)
    {
        let mut verts = Vec::new();
        let mut inds = Vec::new();
        let xform = mat4_translation([0.0, -0.96, 0.0]);
        append_torus(
            &mut verts,
            &mut inds,
            xform,
            0.84,
            0.008,
            64,
            8,
            [0.22, 0.62, 0.88, 1.0],
        );
        append_torus(
            &mut verts,
            &mut inds,
            xform,
            0.52,
            0.006,
            48,
            8,
            [0.45, 0.48, 0.88, 1.0],
        );
        primitives.push(CpuPrimitive {
            vertices: verts,
            indices: inds,
            base_color_factor: [0.50, 0.72, 0.96, 1.0],
            metallic: 0.85,
            roughness: 0.24,
            emissive_strength: 0.35,
            texture_index: None,
        });
    }

    CpuScene3D {
        primitives,
        textures: Vec::new(),
        is_procedural_showcase: true,
    }
}

#[cfg(test)]
fn append_crystal_octahedron(
    verts: &mut Vec<Vertex3D>,
    inds: &mut Vec<u32>,
    xform: [[f32; 4]; 4],
    scale: [f32; 3],
    color: [f32; 4],
) {
    let raw_pts = [
        [0.0, scale[1], 0.0],
        [scale[0], 0.0, 0.0],
        [0.0, 0.0, scale[2]],
        [-scale[0], 0.0, 0.0],
        [0.0, 0.0, -scale[2]],
        [0.0, -scale[1], 0.0],
    ];
    let pts: Vec<[f32; 3]> = raw_pts
        .iter()
        .map(|&p| mat4_transform_point(xform, p))
        .collect();
    let faces = [
        (0, 2, 1),
        (0, 3, 2),
        (0, 4, 3),
        (0, 1, 4),
        (5, 1, 2),
        (5, 2, 3),
        (5, 3, 4),
        (5, 4, 1),
    ];
    for (a, b, c) in faces {
        let p0 = pts[a];
        let p1 = pts[b];
        let p2 = pts[c];
        let n = vec3_normalize(vec3_cross(vec3_sub(p1, p0), vec3_sub(p2, p0)));
        let base = verts.len() as u32;
        verts.push(Vertex3D { position: p0, normal: n, uv: [0.0, 0.0], color });
        verts.push(Vertex3D { position: p1, normal: n, uv: [1.0, 0.0], color });
        verts.push(Vertex3D { position: p2, normal: n, uv: [0.5, 1.0], color });
        inds.extend_from_slice(&[base, base + 1, base + 2]);
    }
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn append_torus(
    verts: &mut Vec<Vertex3D>,
    inds: &mut Vec<u32>,
    xform: [[f32; 4]; 4],
    major_r: f32,
    minor_r: f32,
    major_segs: usize,
    minor_segs: usize,
    color: [f32; 4],
) {
    let base_idx = verts.len() as u32;
    for i in 0..=major_segs {
        let u = (i as f32 / major_segs as f32) * std::f32::consts::TAU;
        let (su, cu) = u.sin_cos();
        for j in 0..=minor_segs {
            let v = (j as f32 / minor_segs as f32) * std::f32::consts::TAU;
            let (sv, cv) = v.sin_cos();

            let r = major_r + minor_r * cv;
            let local_p = [r * cu, minor_r * sv, r * su];
            let local_n = [cv * cu, sv, cv * su];
            let p = mat4_transform_point(xform, local_p);
            let n = mat4_transform_normal(xform, local_n);
            verts.push(Vertex3D {
                position: p,
                normal: n,
                uv: [i as f32 / major_segs as f32, j as f32 / minor_segs as f32],
                color,
            });
        }
    }

    let stride = (minor_segs + 1) as u32;
    for i in 0..major_segs as u32 {
        for j in 0..minor_segs as u32 {
            let a = base_idx + i * stride + j;
            let b = base_idx + (i + 1) * stride + j;
            let c = base_idx + (i + 1) * stride + (j + 1);
            let d = base_idx + i * stride + (j + 1);
            inds.extend_from_slice(&[a, b, d, b, c, d]);
        }
    }
}

// =========================================================================
// Pure-Rust `.glb` / `.gltf` Model Loader (with Auto-Center & Normalization)
// =========================================================================

#[path = "scene_assets.rs"]
mod scene_assets;

const MAX_GLTF_NODE_DEPTH: usize = 64;

fn visit_gltf_node(
    node: &gltf::Node<'_>,
    parent_xform: [[f32; 4]; 4],
    buffers: &[gltf::buffer::Data],
    primitives: &mut Vec<CpuPrimitive>,
    depth: usize,
    budget: &mut scene_assets::Budget,
) -> Result<()> {
    budget.visit(depth)?;
    let raw_local = node.transform().matrix();
    let local = if raw_local
        .iter()
        .all(|col| col.iter().all(|v| v.is_finite()))
    {
        raw_local
    } else {
        mat4_identity()
    };
    let world = mat4_mul(parent_xform, local);

    if let Some(mesh) = node.mesh() {
        for prim in mesh.primitives() {
            if prim.mode() != gltf::mesh::Mode::Triangles {
                continue;
            }
            let Some(position) = prim.get(&gltf::Semantic::Positions) else { continue };
            if prim.attributes().any(|(_, a)| a.count() != position.count()) {
                bail!("Mismatched vertex attribute counts");
            }
            budget.charge(position.count(), prim.indices().map_or(position.count(), |a| a.count()))?;
            let reader = prim.reader(|buf| buffers.get(buf.index()).map(|d| d.0.as_slice()));
            let Some(pos_iter) = reader.read_positions() else {
                continue;
            };
            let raw_positions: Vec<[f32; 3]> = pos_iter.collect();
            if raw_positions.is_empty() {
                continue;
            }

            let raw_normals: Option<Vec<[f32; 3]>> = reader.read_normals().map(|it| it.collect());
            let raw_uvs: Option<Vec<[f32; 2]>> =
                reader.read_tex_coords(0).map(|tc| tc.into_f32().collect());
            let raw_colors: Option<Vec<[f32; 4]>> =
                reader.read_colors(0).map(|c| c.into_rgba_f32().collect());

            let raw_indices: Vec<u32> = match reader.read_indices() {
                Some(idx_reader) => idx_reader.into_u32().collect(),
                None => (0..raw_positions.len() as u32).collect(),
            };
            // Filter out malformed/out-of-bounds triangles and trailing partial indices so DX12/Vulkan never fault.
            let v_count = raw_positions.len() as u32;
            let mut indices = Vec::with_capacity(raw_indices.len());
            for tri in raw_indices.as_chunks::<3>().0 {
                if tri[0] < v_count && tri[1] < v_count && tri[2] < v_count {
                    indices.extend_from_slice(tri);
                }
            }
            if indices.len() < 3 {
                continue;
            }

            let mut vertices: Vec<Vertex3D> = raw_positions
                .iter()
                .enumerate()
                .map(|(i, &p)| {
                    let safe_p = [
                        if p[0].is_finite() { p[0] } else { 0.0 },
                        if p[1].is_finite() { p[1] } else { 0.0 },
                        if p[2].is_finite() { p[2] } else { 0.0 },
                    ];
                    let wp = mat4_transform_point(world, safe_p);
                    let wn = raw_normals
                        .as_ref()
                        .and_then(|ns| ns.get(i).copied())
                        .map(|n| {
                            let safe_n = [
                                if n[0].is_finite() { n[0] } else { 0.0 },
                                if n[1].is_finite() { n[1] } else { 1.0 },
                                if n[2].is_finite() { n[2] } else { 0.0 },
                            ];
                            mat4_transform_normal(world, safe_n)
                        })
                        .unwrap_or([0.0, 0.0, 0.0]);
                    let uv = raw_uvs
                        .as_ref()
                        .and_then(|us| us.get(i).copied())
                        .map(|u| [
                            if u[0].is_finite() { u[0] } else { 0.0 },
                            if u[1].is_finite() { u[1] } else { 0.0 },
                        ])
                        .unwrap_or([0.0, 0.0]);
                    let color = raw_colors
                        .as_ref()
                        .and_then(|cs| cs.get(i).copied())
                        .map(|c| [
                            if c[0].is_finite() { c[0].clamp(0.0, 4.0) } else { 1.0 },
                            if c[1].is_finite() { c[1].clamp(0.0, 4.0) } else { 1.0 },
                            if c[2].is_finite() { c[2].clamp(0.0, 4.0) } else { 1.0 },
                            if c[3].is_finite() { c[3].clamp(0.0, 1.0) } else { 1.0 },
                        ])
                        .unwrap_or([1.0, 1.0, 1.0, 1.0]);
                    Vertex3D {
                        position: wp,
                        normal: wn,
                        uv,
                        color,
                    }
                })
                .collect();

            // Synthesize smooth vertex normals when the .glb/.gltf omits NORMAL attributes.
            if raw_normals.is_none() {
                // Scale all edges by the same extent before the cross product. This
                // preserves relative triangle areas without overflowing or underflowing f32.
                let mut min = [f32::INFINITY; 3];
                let mut max = [f32::NEG_INFINITY; 3];
                for vertex in &vertices {
                    for j in 0..3 {
                        min[j] = min[j].min(vertex.position[j]);
                        max[j] = max[j].max(vertex.position[j]);
                    }
                }
                let span = (0..3).map(|j| f64::from(max[j]) - f64::from(min[j]))
                    .fold(f64::MIN_POSITIVE, f64::max);
                let edge = |a: [f32; 3], b: [f32; 3]| -> [f32; 3] {
                    std::array::from_fn(|j| ((f64::from(a[j]) - f64::from(b[j])) / span) as f32)
                };
                for tri in indices.as_chunks::<3>().0 {
                    let (i0, i1, i2) = (tri[0] as usize, tri[1] as usize, tri[2] as usize);
                    if i0 < vertices.len() && i1 < vertices.len() && i2 < vertices.len() {
                        let p0 = vertices[i0].position;
                        let p1 = vertices[i1].position;
                        let p2 = vertices[i2].position;
                        let fnrm = vec3_cross(edge(p1, p0), edge(p2, p0));
                        for idx in [i0, i1, i2] {
                            vertices[idx].normal = vec3_add(vertices[idx].normal, fnrm);
                        }
                    }
                }
                for v in &mut vertices {
                    v.normal = vec3_normalize(v.normal);
                }
            }

            let mat = prim.material();
            let pbr = mat.pbr_metallic_roughness();
            let raw_bcf = pbr.base_color_factor();
            let base_color_factor = [
                if raw_bcf[0].is_finite() { raw_bcf[0].clamp(0.0, 4.0) } else { 1.0 },
                if raw_bcf[1].is_finite() { raw_bcf[1].clamp(0.0, 4.0) } else { 1.0 },
                if raw_bcf[2].is_finite() { raw_bcf[2].clamp(0.0, 4.0) } else { 1.0 },
                if raw_bcf[3].is_finite() { raw_bcf[3].clamp(0.0, 1.0) } else { 1.0 },
            ];
            let metallic = {
                let m = pbr.metallic_factor();
                if m.is_finite() { m.clamp(0.0, 1.0) } else { 0.0 }
            };
            let roughness = {
                let r = pbr.roughness_factor();
                if r.is_finite() { r.clamp(0.06, 1.0) } else { 0.5 }
            };
            let tex_idx = pbr
                .base_color_texture()
                .map(|info| info.texture().source().index());
            let emissive = mat.emissive_factor();
            let emissive_strength = {
                let e = (emissive[0] + emissive[1] + emissive[2]) / 3.0;
                if e.is_finite() { e.clamp(0.0, 8.0) } else { 0.0 }
            };

            primitives.push(CpuPrimitive {
                vertices,
                indices,
                base_color_factor,
                metallic,
                roughness,
                emissive_strength,
                texture_index: tex_idx,
            });
        }
    }

    for child in node.children() {
        visit_gltf_node(&child, world, buffers, primitives, depth + 1, budget)?;
    }
    Ok(())
}

/// Load any `.glb` or `.gltf` 3D model file, baking node transforms, decoding embedded/external
/// base-color textures, and auto-centering/normalizing bounding box scale for clean framing.
pub fn load_gltf_scene(path: &Path) -> Result<CpuScene3D> {
    let (doc, buffers, textures) = scene_assets::load(path)
        .with_context(|| format!("Failed to load 3D model '{}'", path.display()))?;
    let mut budget = scene_assets::Budget::default();
    let mut primitives = Vec::new();

    if let Some(scene) = doc.default_scene().or_else(|| doc.scenes().next()) {
        for node in scene.nodes() {
            visit_gltf_node(&node, mat4_identity(), &buffers, &mut primitives, 0, &mut budget)?;
        }
    } else {
        for node in doc.nodes() {
            visit_gltf_node(&node, mat4_identity(), &buffers, &mut primitives, 0, &mut budget)?;
        }
    }

    if primitives.is_empty() {
        bail!("3D file '{}' contained no triangle meshes.", path.display());
    }

    let mut scene = CpuScene3D {
        primitives,
        textures,
        is_procedural_showcase: false,
    };
    scene.normalize_bounds(1.75);
    Ok(scene)
}

pub fn verify_gltf_loads(path: &str) -> Result<(usize, usize)> {
    let scene = load_gltf_scene(Path::new(path))?;
    let total_tris: usize = scene.primitives.iter().map(|p| p.indices.len() / 3).sum();
    Ok((scene.primitives.len(), total_tris))
}

// =========================================================================
// GPU 3D Pipelines & Surface Render State
// =========================================================================

pub struct Scene3DPipelines {
    pub frame_bgl: wgpu::BindGroupLayout,
    pub material_bgl: wgpu::BindGroupLayout,
    pub bg_pipeline: wgpu::RenderPipeline,
    pub mesh_pipeline: wgpu::RenderPipeline,
    pub sampler: wgpu::Sampler,
    _fallback_white_tex: wgpu::Texture,
    pub fallback_white_view: wgpu::TextureView,
}

impl Scene3DPipelines {
    pub fn new(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        target_format: wgpu::TextureFormat,
    ) -> Self {
        let frame_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("Scene3D Frame BGL"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::VERTEX | wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            }],
        });

        let material_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("Scene3D Material BGL"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });

        let bg_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("Scene3D Backdrop Layout"),
            bind_group_layouts: &[Some(&frame_bgl)],
            immediate_size: 0,
        });

        let mesh_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("Scene3D Mesh Layout"),
            bind_group_layouts: &[Some(&frame_bgl), Some(&material_bgl)],
            immediate_size: 0,
        });

        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("OurWallpaper Scene3D WGSL"),
            source: wgpu::ShaderSource::Wgsl(SCENE3D_WGSL.into()),
        });

        let bg_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("Scene3D Studio Backdrop Pipeline"),
            layout: Some(&bg_layout),
            vertex: wgpu::VertexState {
                module: &module,
                entry_point: Some("vs_bg"),
                buffers: &[],
                compilation_options: Default::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &module,
                entry_point: Some("fs_bg"),
                targets: &[Some(wgpu::ColorTargetState {
                    format: target_format,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: Default::default(),
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: Some(wgpu::DepthStencilState {
                format: wgpu::TextureFormat::Depth32Float,
                depth_write_enabled: Some(false),
                depth_compare: Some(wgpu::CompareFunction::Always),
                stencil: wgpu::StencilState::default(),
                bias: wgpu::DepthBiasState::default(),
            }),
            multisample: wgpu::MultisampleState::default(),
            multiview_mask: None,
            cache: None,
        });

        let mesh_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("Scene3D Mesh Pipeline"),
            layout: Some(&mesh_layout),
            vertex: wgpu::VertexState {
                module: &module,
                entry_point: Some("vs_main"),
                buffers: &[Some(Vertex3D::LAYOUT)],
                compilation_options: Default::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &module,
                entry_point: Some("fs_main"),
                targets: &[Some(wgpu::ColorTargetState {
                    format: target_format,
                    blend: Some(wgpu::BlendState::ALPHA_BLENDING),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: Default::default(),
            }),
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::TriangleList,
                cull_mode: None, // Keep double-sided meshes (common in glTF) cleanly visible
                ..Default::default()
            },
            depth_stencil: Some(wgpu::DepthStencilState {
                format: wgpu::TextureFormat::Depth32Float,
                depth_write_enabled: Some(true),
                depth_compare: Some(wgpu::CompareFunction::Less),
                stencil: wgpu::StencilState::default(),
                bias: wgpu::DepthBiasState::default(),
            }),
            multisample: wgpu::MultisampleState::default(),
            multiview_mask: None,
            cache: None,
        });

        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("Scene3D Texture Sampler"),
            address_mode_u: wgpu::AddressMode::Repeat,
            address_mode_v: wgpu::AddressMode::Repeat,
            address_mode_w: wgpu::AddressMode::Repeat,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            mipmap_filter: wgpu::MipmapFilterMode::Nearest,
            ..Default::default()
        });

        let fallback_white_tex = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("Scene3D Fallback White Texture"),
            size: wgpu::Extent3d {
                width: 1,
                height: 1,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &fallback_white_tex,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            &[255u8, 255, 255, 255],
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(4),
                rows_per_image: Some(1),
            },
            wgpu::Extent3d {
                width: 1,
                height: 1,
                depth_or_array_layers: 1,
            },
        );
        let fallback_white_view =
            fallback_white_tex.create_view(&wgpu::TextureViewDescriptor::default());

        Self {
            frame_bgl,
            material_bgl,
            bg_pipeline,
            mesh_pipeline,
            sampler,
            _fallback_white_tex: fallback_white_tex,
            fallback_white_view,
        }
    }
}

struct GpuMeshPrimitive {
    vertex_buf: wgpu::Buffer,
    index_buf: wgpu::Buffer,
    index_count: u32,
    material_bg: wgpu::BindGroup,
}

#[derive(Debug, Clone)]
pub enum Scene3DSource {
    GltfPath(PathBuf),
}

pub struct GpuScene3DState {
    pub source: Scene3DSource,
    frame_buf: wgpu::Buffer,
    frame_bg: wgpu::BindGroup,
    meshes: Vec<GpuMeshPrimitive>,
    _textures: Vec<wgpu::Texture>,
    depth_tex: Option<wgpu::Texture>,
    depth_view: Option<wgpu::TextureView>,
    depth_size: (u32, u32),
    smooth_mx: f32,
    smooth_my: f32,
    is_procedural: bool,
}

impl GpuScene3DState {
    pub fn has_meshes(&self) -> bool {
        !self.meshes.is_empty()
    }

    pub fn from_source(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        pipelines: &Scene3DPipelines,
        source: Scene3DSource,
        width: u32,
        height: u32,
    ) -> Result<Self> {
        let cpu = match &source {
            Scene3DSource::GltfPath(p) => load_gltf_scene(p)?,
        };
        Ok(Self::upload_cpu_scene(
            device,
            queue,
            pipelines,
            source,
            &cpu,
            width,
            height,
        ))
    }

    pub fn upload_cpu_scene(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        pipelines: &Scene3DPipelines,
        source: Scene3DSource,
        cpu: &CpuScene3D,
        width: u32,
        height: u32,
    ) -> Self {
        let init_frame = build_frame_uniforms(
            width.max(1),
            height.max(1),
            0.0,
            0.5,
            0.5,
            1.0,
            1.0,
            [1.0, 1.0, 0.0, 1.0],
            cpu.is_procedural_showcase,
        );
        let frame_buf = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("Scene3D Frame Uniform Buffer"),
            contents: bytemuck::bytes_of(&init_frame),
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        });
        let frame_bg = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("Scene3D Frame BG"),
            layout: &pipelines.frame_bgl,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: frame_buf.as_entire_binding(),
            }],
        });

        let max_dim = device.limits().max_texture_dimension_2d.max(256);
        let mut gpu_textures = Vec::with_capacity(cpu.textures.len());
        let mut gpu_views = Vec::with_capacity(cpu.textures.len());
        for tex in &cpu.textures {
            let (up_w, up_h, up_rgba): (u32, u32, std::borrow::Cow<'_, [u8]>) =
                if tex.width > max_dim || tex.height > max_dim {
                    let scale = (max_dim as f64 / tex.width.max(tex.height) as f64).min(1.0);
                    let nw = ((tex.width as f64 * scale).round() as u32).clamp(1, max_dim);
                    let nh = ((tex.height as f64 * scale).round() as u32).clamp(1, max_dim);
                    if let Some(img) = image::RgbaImage::from_raw(tex.width, tex.height, tex.rgba.clone()) {
                        let resized = image::imageops::resize(
                            &img,
                            nw,
                            nh,
                            image::imageops::FilterType::Triangle,
                        );
                        (nw, nh, std::borrow::Cow::Owned(resized.into_raw()))
                    } else {
                        (1, 1, std::borrow::Cow::Owned(vec![255, 255, 255, 255]))
                    }
                } else {
                    let expected = (tex.width as usize)
                        .checked_mul(tex.height as usize)
                        .and_then(|n| n.checked_mul(4));
                    if tex.width > 0 && tex.height > 0 && expected == Some(tex.rgba.len()) {
                        (tex.width, tex.height, std::borrow::Cow::Borrowed(&tex.rgba))
                    } else {
                        (1, 1, std::borrow::Cow::Owned(vec![255, 255, 255, 255]))
                    }
                };

            let t = device.create_texture(&wgpu::TextureDescriptor {
                label: Some("Scene3D BaseColor Texture"),
                size: wgpu::Extent3d {
                    width: up_w,
                    height: up_h,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rgba8Unorm,
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
            });
            queue.write_texture(
                wgpu::TexelCopyTextureInfo {
                    texture: &t,
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                &up_rgba,
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(up_w * 4),
                    rows_per_image: Some(up_h),
                },
                wgpu::Extent3d {
                    width: up_w,
                    height: up_h,
                    depth_or_array_layers: 1,
                },
            );
            let v = t.create_view(&wgpu::TextureViewDescriptor::default());
            gpu_textures.push(t);
            gpu_views.push(v);
        }

        let mut meshes = Vec::with_capacity(cpu.primitives.len());
        for prim in &cpu.primitives {
            let vertex_buf = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some("Scene3D Vertex Buffer"),
                contents: bytemuck::cast_slice(&prim.vertices),
                usage: wgpu::BufferUsages::VERTEX,
            });
            let index_buf = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some("Scene3D Index Buffer"),
                contents: bytemuck::cast_slice(&prim.indices),
                usage: wgpu::BufferUsages::INDEX,
            });
            let has_tex = prim
                .texture_index
                .is_some_and(|idx| idx < gpu_views.len());
            let tex_view = prim
                .texture_index
                .and_then(|idx| gpu_views.get(idx))
                .unwrap_or(&pipelines.fallback_white_view);
            let mat_uniform = MaterialUniforms3D {
                base_color: prim.base_color_factor,
                params: [
                    prim.metallic,
                    prim.roughness,
                    if has_tex { 1.0 } else { 0.0 },
                    prim.emissive_strength,
                ],
            };
            let mat_buf = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some("Scene3D Material Uniform Buffer"),
                contents: bytemuck::bytes_of(&mat_uniform),
                usage: wgpu::BufferUsages::UNIFORM,
            });
            let material_bg = device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("Scene3D Material BG"),
                layout: &pipelines.material_bgl,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: mat_buf.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::TextureView(tex_view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: wgpu::BindingResource::Sampler(&pipelines.sampler),
                    },
                ],
            });
            meshes.push(GpuMeshPrimitive {
                vertex_buf,
                index_buf,
                index_count: prim.indices.len() as u32,
                material_bg,
            });
        }

        let (depth_tex, depth_view) = create_depth_target(device, width.max(1), height.max(1));

        Self {
            source,
            frame_buf,
            frame_bg,
            meshes,
            _textures: gpu_textures,
            depth_tex: Some(depth_tex),
            depth_view: Some(depth_view),
            depth_size: (width.max(1), height.max(1)),
            smooth_mx: 0.5,
            smooth_my: 0.5,
            is_procedural: cpu.is_procedural_showcase,
        }
    }

    pub fn release_vram(&mut self) {
        self.meshes.clear();
        self._textures.clear();
        self.depth_view = None;
        self.depth_tex = None;
        self.depth_size = (0, 0);
    }

    pub fn is_released(&self) -> bool {
        self.meshes.is_empty()
    }

    pub fn reload_if_released(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        pipelines: &Scene3DPipelines,
        width: u32,
        height: u32,
    ) -> Result<()> {
        if !self.is_released() {
            return Ok(());
        }
        let reloaded =
            Self::from_source(device, queue, pipelines, self.source.clone(), width, height)?;
        *self = reloaded;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn render(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        pipelines: &Scene3DPipelines,
        encoder: &mut wgpu::CommandEncoder,
        color_view: &wgpu::TextureView,
        width: u32,
        height: u32,
        elapsed: f32,
        dt: f32,
        mouse_nx: f32,
        mouse_ny: f32,
        brightness: f32,
        oled_mul: f32,
        visual_params: [f32; 4],
    ) {
        if self.meshes.is_empty() {
            return;
        }
        let w = width.max(1);
        let h = height.max(1);
        if self.depth_view.is_none() || self.depth_size != (w, h) {
            let (dt_tex, dt_view) = create_depth_target(device, w, h);
            self.depth_tex = Some(dt_tex);
            self.depth_view = Some(dt_view);
            self.depth_size = (w, h);
        }

        // Weighted smooth exponential camera parallax so desktop cursor tracking feels silky.
        let lerp_t = if dt <= 0.0 {
            0.0
        } else {
            (1.0 - (-dt * 7.5).exp()).clamp(0.02, 1.0)
        };
        self.smooth_mx += (mouse_nx - self.smooth_mx) * lerp_t;
        self.smooth_my += (mouse_ny - self.smooth_my) * lerp_t;

        let uniforms = build_frame_uniforms(
            w,
            h,
            elapsed,
            self.smooth_mx,
            self.smooth_my,
            brightness,
            oled_mul,
            visual_params,
            self.is_procedural,
        );
        queue.write_buffer(&self.frame_buf, 0, bytemuck::bytes_of(&uniforms));

        if oled_mul <= 0.001 {
            let _pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("OurWallpaper 3D Scene OLED Black Clear"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: color_view,
                    resolve_target: None,
                    depth_slice: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                occlusion_query_set: None,
                timestamp_writes: None,
                multiview_mask: None,
            });
            return;
        }

        self.draw_existing(pipelines, encoder, color_view);
    }

    pub(super) fn draw_existing(
        &self, pipelines: &Scene3DPipelines,
        encoder: &mut wgpu::CommandEncoder, color_view: &wgpu::TextureView,
    ) {
        let Some(ref depth_view) = self.depth_view else {
            return;
        };

        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("OurWallpaper 3D Scene Pass"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: color_view,
                resolve_target: None,
                depth_slice: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color {
                        r: 0.008,
                        g: 0.011,
                        b: 0.022,
                        a: 1.0,
                    }),
                    store: wgpu::StoreOp::Store,
                },
            })],
            depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                view: depth_view,
                depth_ops: Some(wgpu::Operations {
                    load: wgpu::LoadOp::Clear(1.0),
                    store: wgpu::StoreOp::Discard,
                }),
                stencil_ops: None,
            }),
            occlusion_query_set: None,
            timestamp_writes: None,
            multiview_mask: None,
        });

        // 1. Studio obsidian radial backdrop
        pass.set_pipeline(&pipelines.bg_pipeline);
        pass.set_bind_group(0, &self.frame_bg, &[]);
        pass.draw(0..3, 0..1);

        // 2. Depth-buffered 3D scene geometry
        pass.set_pipeline(&pipelines.mesh_pipeline);
        pass.set_bind_group(0, &self.frame_bg, &[]);
        for mesh in &self.meshes {
            pass.set_bind_group(1, &mesh.material_bg, &[]);
            pass.set_vertex_buffer(0, mesh.vertex_buf.slice(..));
            pass.set_index_buffer(mesh.index_buf.slice(..), wgpu::IndexFormat::Uint32);
            pass.draw_indexed(0..mesh.index_count, 0, 0..1);
        }
    }
}

fn create_depth_target(
    device: &wgpu::Device,
    width: u32,
    height: u32,
) -> (wgpu::Texture, wgpu::TextureView) {
    let tex = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("Scene3D Depth32Float Target"),
        size: wgpu::Extent3d {
            width: width.max(1),
            height: height.max(1),
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Depth32Float,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
        view_formats: &[],
    });
    let view = tex.create_view(&wgpu::TextureViewDescriptor::default());
    (tex, view)
}

#[allow(clippy::too_many_arguments)]
fn build_frame_uniforms(
    width: u32,
    height: u32,
    elapsed: f32,
    mouse_nx: f32,
    mouse_ny: f32,
    brightness: f32,
    oled_mul: f32,
    visual_params: [f32; 4],
    is_procedural: bool,
) -> FrameUniforms3D {
    let aspect = width.max(1) as f32 / height.max(1) as f32;
    let mx = (mouse_nx - 0.5) * 2.0; // -1..1
    let my = (mouse_ny - 0.5) * 2.0; // -1..1

    // Interactive 3D orbital camera parallax driven by desktop cursor movement
    let cam_yaw = mx * 0.52;
    let cam_pitch = (my * 0.34 + 0.10).clamp(-0.65, 0.72);
    let cam_dist = if is_procedural { 2.65 } else { 2.45 };
    let eye = [
        cam_dist * cam_pitch.cos() * cam_yaw.sin(),
        cam_dist * cam_pitch.sin() + (elapsed * 0.65).sin() * 0.05,
        cam_dist * cam_pitch.cos() * cam_yaw.cos(),
    ];

    let view = mat4_look_at_rh(eye, [0.0, 0.0, 0.0], [0.0, 1.0, 0.0]);
    let proj = mat4_perspective_rh_zo(42.0_f32.to_radians(), aspect, 0.05, 50.0);

    // Smooth idle turntable + gentle floating bob driven by Playback Speed (`elapsed`)
    let spin_y = elapsed * 0.34;
    let tilt_x = (elapsed * 0.52).sin() * 0.07;
    let bob_y = (elapsed * 0.90).sin() * 0.04;
    let model = mat4_mul(
        mat4_translation([0.0, bob_y, 0.0]),
        mat4_mul(mat4_rot_y(spin_y), mat4_rot_x(tilt_x)),
    );
    // Rigid rotation + translation => upper 3x3 of model is orthonormal, so normal_mat = rotation part
    let normal_mat = mat4_mul(mat4_rot_y(spin_y), mat4_rot_x(tilt_x));
    let mvp = mat4_mul(proj, mat4_mul(view, model));

    let light_dir = vec3_normalize([0.55, 0.80, 0.62]);

    FrameUniforms3D {
        mvp,
        model,
        normal_mat,
        camera_pos: [eye[0], eye[1], eye[2], elapsed],
        light_dir: [
            light_dir[0],
            light_dir[1],
            light_dir[2],
            brightness.clamp(0.30, 1.0) * oled_mul.clamp(0.0, 1.0),
        ],
        rim_color_a: [0.22, 0.74, 0.97, 1.15], // #38BDF8 cyan
        rim_color_b: [
            0.51,
            0.55,
            0.97,
            if is_procedural { 0.45 } else { 0.15 }, // #818CF8 indigo + iridescence
        ],
        viewport_params: [width as f32, height as f32, mouse_nx, mouse_ny],
        visual_params,
    }
}

// =========================================================================
// 2.5D/3D Multi-Layer Depth Parallax Scene (for Steam Workshop Scene `.pkg`)
// =========================================================================

pub const PARALLAX_MANIFEST_FILENAME: &str = "ourwallpaper_parallax.json";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ParallaxLayerSpec {
    pub path: String,
    pub depth: f32,
    pub scale: f32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ParallaxManifest {
    pub layers: Vec<ParallaxLayerSpec>,
}

pub struct ParallaxPipelines {
    pub bgl: wgpu::BindGroupLayout,
    pub pipeline: wgpu::RenderPipeline,
    pub sampler: wgpu::Sampler,
}

impl ParallaxPipelines {
    pub fn new(device: &wgpu::Device, target_format: wgpu::TextureFormat) -> Self {
        let bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("Parallax Layer BGL"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });

        let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("Parallax Pipeline Layout"),
            bind_group_layouts: &[Some(&bgl)],
            immediate_size: 0,
        });

        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("OurWallpaper Parallax Scene WGSL"),
            source: wgpu::ShaderSource::Wgsl(PARALLAX_SCENE_WGSL.into()),
        });

        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("Parallax Layer Pipeline"),
            layout: Some(&layout),
            vertex: wgpu::VertexState {
                module: &module,
                entry_point: Some("vs_main"),
                buffers: &[],
                compilation_options: Default::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &module,
                entry_point: Some("fs_main"),
                targets: &[Some(wgpu::ColorTargetState {
                    format: target_format,
                    blend: Some(wgpu::BlendState::ALPHA_BLENDING),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: Default::default(),
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview_mask: None,
            cache: None,
        });

        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("Parallax Linear Sampler"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            address_mode_w: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            mipmap_filter: wgpu::MipmapFilterMode::Nearest,
            ..Default::default()
        });

        Self {
            bgl,
            pipeline,
            sampler,
        }
    }
}

struct GpuParallaxLayer {
    _texture: wgpu::Texture,
    uniform_buf: wgpu::Buffer,
    bind_group: wgpu::BindGroup,
    width: u32,
    height: u32,
    depth: f32,
    scale: f32,
}

pub struct GpuParallaxSceneState {
    pub manifest_path: PathBuf,
    layers: Vec<GpuParallaxLayer>,
    smooth_mx: f32,
    smooth_my: f32,
}

impl GpuParallaxSceneState {
    pub fn has_layers(&self) -> bool {
        !self.layers.is_empty()
    }

    pub fn load(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        pipelines: &ParallaxPipelines,
        manifest_path: &Path,
    ) -> Result<Self> {
        let raw = crate::engine::local_files::read_small(manifest_path, 1024 * 1024)
            .with_context(|| format!("Failed to read parallax manifest {}", manifest_path.display()))?;
        let manifest: ParallaxManifest =
            serde_json::from_slice(&raw).context("Invalid parallax scene manifest JSON")?;
        let base_dir = manifest_path.parent().unwrap_or_else(|| Path::new("."));

        let max_dim = device.limits().max_texture_dimension_2d.max(256);
        let mut layers = Vec::new();
        let mut remaining = 48 * 1024 * 1024_u64;
        for spec in manifest.layers.iter().take(6) {
            let img_path = base_dir.join(&spec.path);
            if !crate::engine::local_files::inside(base_dir, &img_path) {
                bail!("Parallax layer must stay inside its scene folder");
            }
            let raw = crate::engine::local_files::read_small(&img_path, 64 * 1024 * 1024)?;
            let mut rgba = crate::engine::thumbnail::decode_limited(&raw, remaining)?.into_rgba8();
            remaining -= u64::from(rgba.width()) * u64::from(rgba.height());
            let (mut w, mut h) = rgba.dimensions();
            if w == 0 || h == 0 {
                continue;
            }
            if w > max_dim || h > max_dim {
                let scale = (max_dim as f64 / w.max(h) as f64).min(1.0);
                w = ((w as f64 * scale).round() as u32).clamp(1, max_dim);
                h = ((h as f64 * scale).round() as u32).clamp(1, max_dim);
                rgba = image::imageops::resize(&rgba, w, h, image::imageops::FilterType::Triangle);
            }
            let tex = device.create_texture(&wgpu::TextureDescriptor {
                label: Some("Parallax Layer Texture"),
                size: wgpu::Extent3d {
                    width: w,
                    height: h,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rgba8Unorm,
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
            });
            queue.write_texture(
                wgpu::TexelCopyTextureInfo {
                    texture: &tex,
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                rgba.as_raw(),
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(w * 4),
                    rows_per_image: Some(h),
                },
                wgpu::Extent3d {
                    width: w,
                    height: h,
                    depth_or_array_layers: 1,
                },
            );
            let view = tex.create_view(&wgpu::TextureViewDescriptor::default());
            let init_u = ParallaxUniforms {
                screen_size: [1920.0, 1080.0],
                tex_size: [w as f32, h as f32],
                mouse_offset: [0.0, 0.0],
                depth_scale: [spec.depth, spec.scale],
                time_bright: [0.0, 1.0, layers.len() as f32, 0.0],
                visual_params: [1.0, 1.0, 0.0, 1.0],
            };
            let uniform_buf = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some("Parallax Uniform Buffer"),
                contents: bytemuck::bytes_of(&init_u),
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            });
            let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("Parallax Layer BG"),
                layout: &pipelines.bgl,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: uniform_buf.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::TextureView(&view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: wgpu::BindingResource::Sampler(&pipelines.sampler),
                    },
                ],
            });
            layers.push(GpuParallaxLayer {
                _texture: tex,
                uniform_buf,
                bind_group,
                width: w,
                height: h,
                depth: spec.depth.clamp(0.05, 1.2),
                scale: spec.scale.clamp(1.06, 1.35),
            });
        }

        if layers.is_empty() {
            bail!("Parallax scene contained no readable image layers.");
        }

        Ok(Self {
            manifest_path: manifest_path.to_path_buf(),
            layers,
            smooth_mx: 0.0,
            smooth_my: 0.0,
        })
    }

    pub fn release_vram(&mut self) {
        self.layers.clear();
    }

    pub fn reload_if_released(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        pipelines: &ParallaxPipelines,
    ) -> Result<()> {
        if !self.layers.is_empty() {
            return Ok(());
        }
        *self = Self::load(device, queue, pipelines, &self.manifest_path)?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn render(
        &mut self,
        queue: &wgpu::Queue,
        pipelines: &ParallaxPipelines,
        encoder: &mut wgpu::CommandEncoder,
        color_view: &wgpu::TextureView,
        width: u32,
        height: u32,
        elapsed: f32,
        dt: f32,
        mouse_nx: f32,
        mouse_ny: f32,
        brightness: f32,
        oled_mul: f32,
        visual_params: [f32; 4],
    ) {
        if self.layers.is_empty() {
            return;
        }
        let target_mx = (mouse_nx - 0.5) * 2.0;
        let target_my = (mouse_ny - 0.5) * 2.0;
        let lerp_t = if dt <= 0.0 {
            0.0
        } else {
            (1.0 - (-dt * 8.0).exp()).clamp(0.02, 1.0)
        };
        self.smooth_mx += (target_mx - self.smooth_mx) * lerp_t;
        self.smooth_my += (target_my - self.smooth_my) * lerp_t;

        let oled_dim = (1.0 - oled_mul.clamp(0.0, 1.0)).clamp(0.0, 1.0);
        for (idx, layer) in self.layers.iter().enumerate() {
            let u = ParallaxUniforms {
                screen_size: [width.max(1) as f32, height.max(1) as f32],
                tex_size: [layer.width as f32, layer.height as f32],
                mouse_offset: [self.smooth_mx, self.smooth_my],
                depth_scale: [layer.depth, layer.scale],
                time_bright: [elapsed, brightness.clamp(0.30, 1.0), idx as f32, oled_dim],
                visual_params,
            };
            queue.write_buffer(&layer.uniform_buf, 0, bytemuck::bytes_of(&u));
        }

        if oled_mul <= 0.001 {
            let _pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("OurWallpaper 3D Parallax OLED Black Clear"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: color_view,
                    resolve_target: None,
                    depth_slice: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                occlusion_query_set: None,
                timestamp_writes: None,
                multiview_mask: None,
            });
            return;
        }

        self.draw_existing(pipelines, encoder, color_view);
    }

    pub(super) fn draw_existing(
        &self, pipelines: &ParallaxPipelines,
        encoder: &mut wgpu::CommandEncoder, color_view: &wgpu::TextureView,
    ) {
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("OurWallpaper 3D Parallax Pass"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: color_view,
                resolve_target: None,
                depth_slice: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                    store: wgpu::StoreOp::Store,
                },
            })],
            depth_stencil_attachment: None,
            occlusion_query_set: None,
            timestamp_writes: None,
            multiview_mask: None,
        });

        pass.set_pipeline(&pipelines.pipeline);
        for layer in &self.layers {
            pass.set_bind_group(0, &layer.bind_group, &[]);
            pass.draw(0..3, 0..1);
        }
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::engine::shaders::validate_wgsl;

    pub(crate) fn build_minimal_valid_glb(offset: [f32; 3], scale: f32) -> Vec<u8> {
        // Construct a standards-compliant binary glTF 2.0 (.glb) single triangle with offset & scale.
        let pts: [[f32; 3]; 3] = [
            [offset[0], offset[1] + scale, offset[2]],
            [offset[0] - scale, offset[1] - scale, offset[2]],
            [offset[0] + scale, offset[1] - scale, offset[2]],
        ];
        let mut bin = Vec::new();
        for p in &pts {
            for c in p {
                bin.extend_from_slice(&c.to_le_bytes());
            }
        }
        // Pad binary chunk to 4-byte boundary
        while bin.len() % 4 != 0 {
            bin.push(0);
        }
        let min_x = offset[0] - scale;
        let min_y = offset[1] - scale;
        let min_z = offset[2];
        let max_x = offset[0] + scale;
        let max_y = offset[1] + scale;
        let max_z = offset[2];

        let json = format!(
            r#"{{"asset":{{"version":"2.0"}},"scene":0,"scenes":[{{"nodes":[0]}}],"nodes":[{{"mesh":0}}],"meshes":[{{"primitives":[{{"attributes":{{"POSITION":0}}}}]}}],"buffers":[{{"byteLength":{}}}],"bufferViews":[{{"buffer":0,"byteOffset":0,"byteLength":{}}}],"accessors":[{{"bufferView":0,"componentType":5126,"count":3,"type":"VEC3","min":[{},{},{}],"max":[{},{},{}]}}]}}"#,
            bin.len(),
            bin.len(),
            min_x,
            min_y,
            min_z,
            max_x,
            max_y,
            max_z
        );
        let mut json_bytes = json.into_bytes();
        while json_bytes.len() % 4 != 0 {
            json_bytes.push(b' ');
        }

        let total_len = 12 + 8 + json_bytes.len() + 8 + bin.len();
        let mut glb = Vec::with_capacity(total_len);
        glb.extend_from_slice(b"glTF");
        glb.extend_from_slice(&2u32.to_le_bytes());
        glb.extend_from_slice(&(total_len as u32).to_le_bytes());
        // JSON chunk
        glb.extend_from_slice(&(json_bytes.len() as u32).to_le_bytes());
        glb.extend_from_slice(&0x4E4F_534Au32.to_le_bytes());
        glb.extend_from_slice(&json_bytes);
        // BIN chunk
        glb.extend_from_slice(&(bin.len() as u32).to_le_bytes());
        glb.extend_from_slice(&0x004E_4942u32.to_le_bytes());
        glb.extend_from_slice(&bin);
        glb
    }

    #[test]
    fn face_normals_keep_direction_across_model_scales() {
        for scale in [1e-12_f32, 1.0, 1e30] {
            let normal = vec3_normalize([scale, 0.0, -scale]);
            assert!((normal[0] - std::f32::consts::FRAC_1_SQRT_2).abs() < 1e-6);
            assert_eq!(normal[0], -normal[2]);
        }
        for x in [0.0, f32::INFINITY, f32::NAN] {
            assert_eq!(vec3_normalize([x, 0.0, 0.0]), [0.0, 1.0, 0.0]);
        }
    }

    #[test]
    fn scene3d_and_parallax_wgsl_validate_and_align() {
        assert_eq!(std::mem::size_of::<Vertex3D>() % 16, 0);
        assert_eq!(std::mem::size_of::<FrameUniforms3D>() % 16, 0);
        assert_eq!(std::mem::size_of::<MaterialUniforms3D>() % 16, 0);
        assert_eq!(std::mem::size_of::<ParallaxUniforms>() % 16, 0);

        validate_wgsl(SCENE3D_WGSL).expect("scene3d.wgsl must validate via naga");
        validate_wgsl(PARALLAX_SCENE_WGSL).expect("parallax_scene.wgsl must validate via naga");
    }

    #[test]
    fn tiny_and_large_glb_triangles_keep_framing_and_lighting() {
        let path = std::env::temp_dir().join(format!("ow_triangle_{}.glb", std::process::id()));
        for scale in [1e-25, 1e25] {
            std::fs::write(&path, build_minimal_valid_glb([0.0; 3], scale)).unwrap();
            let scene = load_gltf_scene(&path).unwrap();
            let (min, max) = scene.bounding_box();
            assert!((max[0] - min[0] - 1.75).abs() < 1e-4);
            for v in &scene.primitives[0].vertices {
                assert_eq!(v.normal, [0., 0., 1.]);
            }
        }
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn loads_glb_and_auto_centers_and_normalizes_bounds() {
        let glb_bytes = build_minimal_valid_glb([100.0, -50.0, 25.0], 40.0);
        let tmp = std::env::temp_dir().join(format!(
            "ourwallpaper_test_model_{}.glb",
            std::process::id()
        ));
        std::fs::write(&tmp, &glb_bytes).expect("write synthetic glb");

        let scene = load_gltf_scene(&tmp).expect("should import synthetic .glb");
        let _ = std::fs::remove_file(&tmp);

        assert_eq!(scene.primitives.len(), 1);
        assert_eq!(scene.primitives[0].vertices.len(), 3);
        // Normals synthesized cleanly when absent from GLB
        let n = scene.primitives[0].vertices[0].normal;
        assert!((n[0] * n[0] + n[1] * n[1] + n[2] * n[2] - 1.0).abs() < 1e-3);

        let (min_p, max_p) = scene.bounding_box();
        let center = [
            (min_p[0] + max_p[0]) * 0.5,
            (min_p[1] + max_p[1]) * 0.5,
            (min_p[2] + max_p[2]) * 0.5,
        ];
        assert!(center[0].abs() < 1e-3 && center[1].abs() < 1e-3 && center[2].abs() < 1e-3);
        let max_dim = (max_p[0] - min_p[0])
            .max(max_p[1] - min_p[1])
            .max(max_p[2] - min_p[2]);
        assert!((max_dim - 1.75).abs() < 1e-2);
    }

    #[test]
    fn built_in_obsidian_crystal_mesh_is_valid_and_bounded() {
        let scene = build_obsidian_crystal_scene();
        assert!(scene.is_procedural_showcase);
        assert!(scene.primitives.len() >= 5);
        let total_verts: usize = scene.primitives.iter().map(|p| p.vertices.len()).sum();
        let total_tris: usize = scene.primitives.iter().map(|p| p.indices.len() / 3).sum();
        assert!(total_verts > 500, "expected rich procedural 3D geometry");
        assert!(total_tris > 800, "expected rich procedural 3D triangles");
    }

    #[test]
    fn scene3d_oled_mul_reaches_dim_and_pure_black_without_030_clamp() {
        let normal = build_frame_uniforms(1920, 1080, 0.0, 0.5, 0.5, 0.0, 1.0, [1.0, 1.0, 0.0, 1.0], false);
        assert!((normal.light_dir[3] - 0.30).abs() < 1e-6);
        let dimmed = build_frame_uniforms(1920, 1080, 0.0, 0.5, 0.5, 1.0, 0.15, [1.0, 1.0, 0.0, 1.0], false);
        assert!((dimmed.light_dir[3] - 0.15).abs() < 1e-6);
        let black = build_frame_uniforms(1920, 1080, 0.0, 0.5, 0.5, 1.0, 0.0, [1.0, 1.0, 0.0, 1.0], false);
        assert_eq!(black.light_dir[3], 0.0);
    }
}
