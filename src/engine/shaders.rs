use anyhow::{Context, Result};
use naga::ShaderStage;
use naga::front::wgsl as wgsl_in;
use naga::valid::{Capabilities, ValidationFlags, Validator};

#[derive(Debug, Clone, Copy)]
pub struct BuiltinShader {
    pub id: &'static str,
    pub name: &'static str,
    pub subtitle: &'static str,
    pub wgsl_source: &'static str,
    /// Showcase preview timestamp (seconds) that highlights this shader's signature visual.
    pub preview_time: f32,
}

#[derive(Debug, Clone)]
pub struct ValidatedWgslProgram {
    pub wgsl_source: String,
    pub vertex_entry: String,
    pub fragment_entry: String,
}

pub const VIDEO_BLIT_WGSL: &str = include_str!("../../shaders/video_blit.wgsl");

pub const BUILTIN_SHADERS: &[BuiltinShader] = &[BuiltinShader {
    id: "starfield_nebula",
    name: "Starfield Nebula",
    subtitle: "Deep parallax starfield with volumetric nebula clouds",
    wgsl_source: include_str!("../../shaders/starfield_nebula.wgsl"),
    preview_time: 7.5,
}];

pub fn find_builtin(id: &str) -> Option<&'static BuiltinShader> {
    BUILTIN_SHADERS.iter().find(|s| s.id == id)
}

pub fn builtin_ids() -> Vec<&'static str> {
    BUILTIN_SHADERS.iter().map(|s| s.id).collect()
}

/// Validate a WGSL shader string via `naga` and verify it exposes vertex and fragment entry points.
pub fn validate_wgsl(source: &str) -> Result<ValidatedWgslProgram> {
    let module = wgsl_in::parse_str(source)
        .map_err(|err| anyhow::anyhow!("WGSL syntax error:\n{}", err.emit_to_string(source)))?;

    let mut validator = Validator::new(ValidationFlags::all(), Capabilities::default());
    validator
        .validate(&module)
        .map_err(|err| anyhow::anyhow!("WGSL validation error:\n{}", err.emit_to_string(source)))?;

    let mut vertex_entry = None;
    let mut fragment_entry = None;
    for ep in &module.entry_points {
        match ep.stage {
            ShaderStage::Vertex => vertex_entry = Some(ep.name.clone()),
            ShaderStage::Fragment => fragment_entry = Some(ep.name.clone()),
            _ => {}
        }
    }

    let vertex_entry = vertex_entry.context("WGSL shader must contain a `@vertex` entry point")?;
    let fragment_entry =
        fragment_entry.context("WGSL shader must contain a `@fragment` entry point")?;

    Ok(ValidatedWgslProgram {
        wgsl_source: source.to_string(),
        vertex_entry,
        fragment_entry,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_builtin_wgsl_shaders_validate_cleanly() {
        validate_wgsl(VIDEO_BLIT_WGSL).expect("video_blit.wgsl must validate");
        validate_wgsl(include_str!("shaders/fade.wgsl")).expect("fade.wgsl must validate");
        validate_wgsl(include_str!("shaders/clock.wgsl")).expect("clock.wgsl must validate");
        validate_wgsl(include_str!("shaders/scene3d.wgsl")).expect("scene3d.wgsl must validate");
        validate_wgsl(include_str!("shaders/parallax_scene.wgsl"))
            .expect("parallax_scene.wgsl must validate");

        assert_eq!(BUILTIN_SHADERS.len(), 1);
        assert_eq!(BUILTIN_SHADERS[0].id, "starfield_nebula");
        for shader in BUILTIN_SHADERS {
            let compiled = validate_wgsl(shader.wgsl_source)
                .unwrap_or_else(|e| panic!("Built-in shader `{}` failed: {e}", shader.id));
            assert_eq!(compiled.vertex_entry, "vs_main");
            assert_eq!(compiled.fragment_entry, "fs_main");
        }
    }
}
