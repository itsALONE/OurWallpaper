use anyhow::{Context, Result, bail};
use naga::ShaderStage;
use naga::back::wgsl as wgsl_out;
use naga::front::glsl as glsl_in;
use naga::front::wgsl as wgsl_in;
use naga::valid::{Capabilities, ValidationFlags, Validator};

/// Compiled shader ready to be consumed by `wgpu`.
#[derive(Debug, Clone)]
pub struct CompiledShaderProgram {
    /// Complete WGSL source containing either both vertex+fragment or fragment-only entry point.
    pub wgsl_source: String,
    /// If `Some`, vertex shader is inside `wgsl_source`; if `None`, pair with `FULLSCREEN_TRIANGLE_VS_WGSL`.
    pub vertex_entry: Option<String>,
    pub fragment_entry: String,
}

/// Validate a WGSL shader string via `naga` and verify it exposes a fragment entry point.
pub fn validate_wgsl(source: &str) -> Result<CompiledShaderProgram> {
    let module = wgsl_in::parse_str(source).map_err(|err| {
        anyhow::anyhow!("WGSL syntax error:\n{}", err.emit_to_string(source))
    })?;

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

    let fragment_entry = fragment_entry.context(
        "WGSL shader must contain a `@fragment` entry point (e.g. `fn fs_main(...) -> @location(0) vec4<f32>`)",
    )?;

    Ok(CompiledShaderProgram {
        wgsl_source: source.to_string(),
        vertex_entry,
        fragment_entry,
    })
}

/// Inspect raw Shadertoy GLSL for unsupported multi-pass / external texture channel features
/// and produce an actionable diagnostic message before attempting GLSL compilation.
fn check_shadertoy_compatibility(source: &str) -> Result<()> {
    let mut unsupported = Vec::new();
    for marker in [
        "Buffer A",
        "Buffer B",
        "Buffer C",
        "Buffer D",
        "mainCubemap",
        "mainSound",
    ] {
        if source.contains(marker) {
            unsupported.push(marker);
        }
    }
    if !unsupported.is_empty() {
        bail!(
            "Unsupported multi-pass / auxiliary Shadertoy construct(s) detected: {}. \
             LumenWall currently runs single-pass Image shaders (`mainImage(out vec4 fragColor, in vec2 fragCoord)`).",
            unsupported.join(", ")
        );
    }

    let mut channels = Vec::new();
    for ch in ["iChannel0", "iChannel1", "iChannel2", "iChannel3"] {
        if source.contains(ch) {
            channels.push(ch);
        }
    }
    if !channels.is_empty() {
        bail!(
            "This Shadertoy shader references texture/buffer channel(s) ({}) which require multi-pass buffers or external assets not supported in single-pass mode. \
             Tip: for audio-reactive shaders, replace `iChannel0` lookups with `lumenAudio(band)` or `iAudioBass` / `iAudioMid` / `iAudioHigh`.",
            channels.join(", ")
        );
    }

    Ok(())
}

/// Wrap a standard Shadertoy `mainImage(out vec4 fragColor, in vec2 fragCoord)` GLSL snippet
/// with LumenWall's uniform block, transpile & validate through `naga` (glsl-in -> wgsl-out),
/// and return clean WGSL ready for `wgpu`.
pub fn transpile_shadertoy_glsl(raw_source: &str) -> Result<CompiledShaderProgram> {
    let trimmed = raw_source.trim();
    if trimmed.is_empty() {
        bail!("Shader source is empty. Paste a Shadertoy `mainImage` GLSL function.");
    }

    check_shadertoy_compatibility(trimmed)?;

    let wrapped_glsl = if trimmed.contains("#version") {
        trimmed.to_string()
    } else {
        if !trimmed.contains("mainImage") {
            bail!(
                "GLSL source does not contain `mainImage(out vec4 fragColor, in vec2 fragCoord)` or a `#version 450` header."
            );
        }

        // Note: Standard Shadertoy shaders use `iResolution`, `iTime`, `iTimeDelta`, `iFrame`, `iMouse`.
        // We populate global variables in `main()` right before invoking `mainImage` so user code
        // can read them anywhere cleanly inside GLSL 450 without name clashes.
        format!(
            r#"#version 450

layout(set = 0, binding = 0, std140) uniform LumenUniforms {{
    vec4 _lumen_res;
    vec4 _lumen_time;
    vec4 _lumen_mouse;
    vec4 _lumen_audio_levels;
    vec4 _lumen_audio[16];
}};

layout(location = 0) out vec4 _lumen_out_color;

vec3 iResolution;
float iTime;
float iTimeDelta;
int iFrame;
vec4 iMouse;
vec4 iDate;
float iSampleRate;
float iAudioBass;
float iAudioMid;
float iAudioHigh;
float iAudio[64];

float lumenAudio(int band) {{
    int b = clamp(band, 0, 63);
    vec4 v = _lumen_audio[b / 4];
    int rem = b - (b / 4) * 4;
    if (rem == 0) return v.x;
    if (rem == 1) return v.y;
    if (rem == 2) return v.z;
    return v.w;
}}

// --- User Shadertoy Source ---
{user_code}
// --- End User Shadertoy Source ---

void main() {{
    iResolution = _lumen_res.xyz;
    iTime = _lumen_time.x;
    iTimeDelta = _lumen_time.y;
    iFrame = int(_lumen_time.z);
    iMouse = _lumen_mouse;
    iDate = vec4(2026.0, 1.0, 1.0, _lumen_time.x);
    iSampleRate = 48000.0;
    iAudioBass = _lumen_audio_levels.x;
    iAudioMid = _lumen_audio_levels.y;
    iAudioHigh = _lumen_audio_levels.z;
    for (int i = 0; i < 16; ++i) {{
        vec4 av = _lumen_audio[i];
        iAudio[i * 4 + 0] = av.x;
        iAudio[i * 4 + 1] = av.y;
        iAudio[i * 4 + 2] = av.z;
        iAudio[i * 4 + 3] = av.w;
    }}

    vec2 fragCoord = vec2(gl_FragCoord.x, _lumen_res.y - gl_FragCoord.y);
    vec4 fragColor = vec4(0.0, 0.0, 0.0, 1.0);
    mainImage(fragColor, fragCoord);
    _lumen_out_color = vec4(fragColor.rgb, 1.0);
}}
"#,
            user_code = trimmed
        )
    };

    let mut frontend = glsl_in::Frontend::default();
    let options = glsl_in::Options::from(ShaderStage::Fragment);
    let module = frontend.parse(&options, &wrapped_glsl).map_err(|errors| {
        let details = errors
            .errors
            .iter()
            .map(|e| format!("  - {e}"))
            .collect::<Vec<_>>()
            .join("\n");
        anyhow::anyhow!("GLSL / Shadertoy parse error:\n{details}")
    })?;

    let mut validator = Validator::new(ValidationFlags::all(), Capabilities::default());
    let module_info = validator
        .validate(&module)
        .map_err(|err| anyhow::anyhow!("Transpiled shader validation failed:\n{err}"))?;

    let wgsl_source =
        wgsl_out::write_string(&module, &module_info, wgsl_out::WriterFlags::empty())
            .context("Failed to emit WGSL from transpiled GLSL")?;

    let fragment_entry = module
        .entry_points
        .iter()
        .find(|ep| ep.stage == ShaderStage::Fragment)
        .map(|ep| ep.name.clone())
        .unwrap_or_else(|| "main".to_string());

    // Re-validate emitted WGSL to guarantee 100% compatibility with wgpu.
    validate_wgsl(&wgsl_source).context("Internal WGSL re-validation failed after GLSL transpile")?;

    Ok(CompiledShaderProgram {
        wgsl_source,
        vertex_entry: None,
        fragment_entry,
    })
}

/// Extract a 6-character Shadertoy ID from a full URL (`https://www.shadertoy.com/view/XsXXDn`) or raw ID.
pub fn extract_shadertoy_id(input: &str) -> Option<String> {
    let trimmed = input.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return None;
    }
    let candidate = if let Some(idx) = trimmed.rfind("/view/") {
        &trimmed[idx + 6..]
    } else if let Some(idx) = trimmed.rfind('/') {
        &trimmed[idx + 1..]
    } else {
        trimmed
    };
    let clean = candidate.split(&['?', '#'][..]).next().unwrap_or("");
    if (4..=12).contains(&clean.len()) && clean.chars().all(|c| c.is_ascii_alphanumeric()) {
        Some(clean.to_string())
    } else {
        None
    }
}

/// Fetch a Shadertoy shader's `Image` pass GLSL source by ID or URL using `ureq`.
/// Works with a free Shadertoy API key (`https://www.shadertoy.com/myapps`), and clearly explains
/// if Shadertoy requires an API key or blocks unauthenticated requests.
pub fn fetch_shadertoy_glsl(input: &str, api_key: &str) -> Result<(String, String)> {
    let id = extract_shadertoy_id(input)
        .context("Invalid Shadertoy ID or URL. Expected e.g. `XsXXDn` or `https://www.shadertoy.com/view/XsXXDn`.")?;

    let key = api_key.trim();
    if key.is_empty() {
        bail!(
            "Shadertoy's public REST API requires a free API key (from shadertoy.com/myapps), \
             or you can copy the GLSL `mainImage(...)` code from https://www.shadertoy.com/view/{id} and paste it directly below."
        );
    }

    let url = format!("https://www.shadertoy.com/api/v1/shaders/{id}?key={key}");
    let mut response = ureq::get(&url)
        .header("User-Agent", "LumenWall/0.1 (Windows Live Wallpaper Engine)")
        .call()
        .map_err(|e| {
            anyhow::anyhow!(
                "Failed to fetch Shadertoy shader `{id}`: {e}. You can also copy the GLSL directly and paste it into the editor."
            )
        })?;

    let body_text = response
        .body_mut()
        .read_to_string()
        .context("Failed to read Shadertoy API response body")?;
    let body: serde_json::Value =
        serde_json::from_str(&body_text).context("Shadertoy API did not return valid JSON")?;

    if let Some(err) = body.get("Error").and_then(|v| v.as_str()) {
        bail!("Shadertoy API error for `{id}`: {err}");
    }

    let shader = body
        .get("Shader")
        .context("Unexpected Shadertoy JSON response (missing `Shader` field)")?;
    let name = shader
        .get("info")
        .and_then(|i| i.get("name"))
        .and_then(|n| n.as_str())
        .unwrap_or(&id)
        .to_string();

    let renderpasses = shader
        .get("renderpass")
        .and_then(|r| r.as_array())
        .context("Shadertoy response missing `renderpass` array")?;

    if renderpasses.len() > 1 {
        let pass_names: Vec<&str> = renderpasses
            .iter()
            .filter_map(|p| p.get("name").and_then(|n| n.as_str()))
            .collect();
        bail!(
            "Shader `{name}` uses multiple passes ({}) which are not supported in single-pass mode.",
            pass_names.join(", ")
        );
    }

    let image_pass = renderpasses
        .iter()
        .find(|p| p.get("type").and_then(|t| t.as_str()) == Some("image"))
        .or_else(|| renderpasses.first())
        .context("No Image renderpass found in Shadertoy shader")?;

    let code = image_pass
        .get("code")
        .and_then(|c| c.as_str())
        .context("Image renderpass contained no GLSL source")?
        .to_string();

    Ok((name, code))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::shaders::{BUILTIN_SHADERS, FULLSCREEN_TRIANGLE_VS_WGSL, VIDEO_BLIT_WGSL};

    #[test]
    fn all_builtin_wgsl_shaders_validate_cleanly() {
        validate_wgsl(VIDEO_BLIT_WGSL).expect("video_blit.wgsl must validate");

        // Also validate shared vertex shader parses cleanly via naga
        let vs_mod = wgsl_in::parse_str(FULLSCREEN_TRIANGLE_VS_WGSL)
            .expect("fullscreen triangle VS must parse");
        let mut validator = Validator::new(ValidationFlags::all(), Capabilities::default());
        validator
            .validate(&vs_mod)
            .expect("fullscreen triangle VS must validate");

        assert_eq!(BUILTIN_SHADERS.len(), 5);
        for shader in BUILTIN_SHADERS {
            let compiled = validate_wgsl(shader.wgsl_source)
                .unwrap_or_else(|e| panic!("Built-in shader `{}` failed: {e}", shader.id));
            assert_eq!(compiled.vertex_entry.as_deref(), Some("vs_main"));
            assert_eq!(compiled.fragment_entry, "fs_main");
        }
    }

    #[test]
    fn sample_shadertoy_glsl_transpiles_to_valid_wgsl() {
        let sample_glsl = r#"
void mainImage( out vec4 fragColor, in vec2 fragCoord )
{
    vec2 uv = fragCoord / iResolution.xy;
    vec3 col = 0.5 + 0.5 * cos(iTime + uv.xyx + vec3(0.0, 2.0, 4.0));
    col += vec3(iAudioBass * 0.25, iAudioMid * 0.15, lumenAudio(8) * 0.2);
    float d = length(uv - iMouse.zw);
    col += exp(-d * 10.0) * 0.35;
    fragColor = vec4(col, 1.0);
}
"#;
        let program = transpile_shadertoy_glsl(sample_glsl)
            .expect("Standard Shadertoy GLSL must transpile to valid WGSL");
        assert!(program.vertex_entry.is_none());
        assert!(!program.wgsl_source.is_empty());
        assert_eq!(program.fragment_entry, "main");
    }

    #[test]
    fn shadertoy_multipass_produces_helpful_error() {
        let multipass = r#"
void mainImage(out vec4 fragColor, in vec2 fragCoord) {
    vec2 uv = fragCoord / iResolution.xy;
    fragColor = texture(iChannel0, uv) + texture(iChannel1, uv);
}
"#;
        let err = transpile_shadertoy_glsl(multipass).expect_err("Should reject iChannel buffers");
        let msg = err.to_string();
        assert!(msg.contains("iChannel0"));
        assert!(msg.contains("single-pass"));
    }

    #[test]
    fn extract_shadertoy_id_variants() {
        assert_eq!(
            extract_shadertoy_id("https://www.shadertoy.com/view/XsXXDn"),
            Some("XsXXDn".to_string())
        );
        assert_eq!(
            extract_shadertoy_id("XsXXDn"),
            Some("XsXXDn".to_string())
        );
        assert_eq!(
            extract_shadertoy_id("https://shadertoy.com/view/MdX3Rr/"),
            Some("MdX3Rr".to_string())
        );
    }
}
