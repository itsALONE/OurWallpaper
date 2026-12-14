#[derive(Debug, Clone, Copy)]
pub struct BuiltinShader {
    pub id: &'static str,
    pub name: &'static str,
    pub subtitle: &'static str,
    pub accent_primary: [u8; 3],
    pub accent_secondary: [u8; 3],
    pub wgsl_source: &'static str,
}

pub const FULLSCREEN_TRIANGLE_VS_WGSL: &str = r#"
@vertex
fn vs_main(@builtin(vertex_index) vi: u32) -> @builtin(position) vec4<f32> {
    let x = f32(i32(vi & 1u) * 4 - 1);
    let y = f32(i32(vi & 2u) * 2 - 1);
    return vec4<f32>(x, y, 0.0, 1.0);
}
"#;

pub const VIDEO_BLIT_WGSL: &str = include_str!("../../shaders/video_blit.wgsl");

pub const BUILTIN_SHADERS: &[BuiltinShader] = &[
    BuiltinShader {
        id: "aurora_veil",
        name: "Aurora Veil",
        subtitle: "Volumetric northern lights over an obsidian arctic sky",
        accent_primary: [24, 232, 152],
        accent_secondary: [132, 58, 245],
        wgsl_source: include_str!("../../shaders/aurora_veil.wgsl"),
    },
    BuiltinShader {
        id: "neon_plasma",
        name: "Neon Plasma",
        subtitle: "Liquid violet & cyan iridescence with recursive domain warping",
        accent_primary: [158, 52, 235],
        accent_secondary: [22, 218, 245],
        wgsl_source: include_str!("../../shaders/neon_plasma.wgsl"),
    },
    BuiltinShader {
        id: "cyber_horizon",
        name: "Cyber Horizon",
        subtitle: "Synthwave perspective grid with audio-reactive sunset horizon",
        accent_primary: [248, 48, 156],
        accent_secondary: [255, 198, 58],
        wgsl_source: include_str!("../../shaders/cyber_horizon.wgsl"),
    },
    BuiltinShader {
        id: "starfield_nebula",
        name: "Starfield Nebula",
        subtitle: "Deep parallax cosmic starfield with volumetric nebula clouds",
        accent_primary: [58, 162, 232],
        accent_secondary: [215, 68, 134],
        wgsl_source: include_str!("../../shaders/starfield_nebula.wgsl"),
    },
    BuiltinShader {
        id: "reactive_ripples",
        name: "Reactive Ripples",
        subtitle: "Dark obsidian metallic fluid reacting to cursor & bass beats",
        accent_primary: [34, 198, 238],
        accent_secondary: [120, 74, 218],
        wgsl_source: include_str!("../../shaders/reactive_ripples.wgsl"),
    },
];

pub fn find_builtin(id: &str) -> Option<&'static BuiltinShader> {
    BUILTIN_SHADERS.iter().find(|s| s.id == id)
}

pub fn builtin_ids() -> Vec<&'static str> {
    BUILTIN_SHADERS.iter().map(|s| s.id).collect()
}
