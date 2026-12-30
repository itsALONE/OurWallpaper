use crate::config::{
    MAX_BLUR, MAX_BRIGHTNESS, MAX_CONTRAST, MAX_SATURATION, MIN_BLUR, MIN_BRIGHTNESS, MIN_CONTRAST,
    MIN_SATURATION,
};
use bytemuck::{Pod, Zeroable};

/// Std140-aligned uniform buffer shared across all built-in WGSL showcase shaders.
/// Total size: 16*4 + 16*16 = 320 bytes (strictly 16-byte aligned).
#[repr(C)]
#[derive(Debug, Clone, Copy, Pod, Zeroable)]
pub struct ShaderUniforms {
    /// `.xyz` = `(width, height, aspect_ratio)`, `.w` = live brightness multiplier (`0.30..=1.00`)
    pub i_resolution: [f32; 4],
    /// `.x` = speed-scaled elapsed time (sec), `.y` = frame delta (sec), `.z` = frame counter, `.w` = 0.0
    pub i_time_params: [f32; 4],
    /// `.xy` = cursor in surface pixels (bottom-left origin), `.zw` = normalized cursor [0..1]
    pub i_mouse: [f32; 4],
    /// Visual adjustment parameters packed into std140 slot 3 (audio reactivity disabled):
    /// `[contrast (0.5..=1.5), saturation (0.0..=2.0), blur_radius (0.0..=10.0), active_flag (1.0)]`.
    pub i_audio_levels: [f32; 4],
    /// Reserved (64 zeroed bands packed into 16 `vec4<f32>` for std140 layout stability).
    pub i_audio: [[f32; 4]; 16],
}

impl Default for ShaderUniforms {
    fn default() -> Self {
        Self {
            i_resolution: [1920.0, 1080.0, 1920.0 / 1080.0, 1.0],
            i_time_params: [0.0, 1.0 / 60.0, 0.0, 0.0],
            i_mouse: [960.0, 540.0, 0.5, 0.5],
            i_audio_levels: [1.0, 1.0, 0.0, 1.0],
            i_audio: [[0.0; 4]; 16],
        }
    }
}

/// Uniform buffer for the hardware-accelerated video & static-image mastering shader (`shaders/video_blit.wgsl`).
/// Total size: 128 bytes (strictly 16-byte aligned).
#[repr(C)]
#[derive(Debug, Clone, Copy, Pod, Zeroable)]
pub struct VideoUniforms {
    pub screen_size: [f32; 2],
    pub video_size: [f32; 2],
    pub scaling_mode: u32,
    /// `0` = BGRA (`Bgra8Unorm`), `1` = native NV12 (`R8Unorm` Y + `Rg8Unorm` UV with GPU conversion).
    pub pixel_format: u32,
    /// Live wallpaper brightness multiplier (`0.30..=1.00`, default `1.00`).
    pub brightness: f32,
    /// Live wallpaper contrast multiplier (`0.50..=1.50`, default `1.00`).
    pub contrast: f32,
    /// Live luma-preserving saturation multiplier (`0.00..=2.00`, default `1.00`).
    pub saturation: f32,
    /// Single-pass Gaussian/Kawase blur radius (`0.0..=10.0`, default `0.0`).
    pub blur_radius: f32,
    /// Smooth-loop crossfade multiplier (`0.0..=1.0`, default `1.0`).
    pub loop_fade: f32,
    pub _pad: f32,
    pub framing: [f32; 4],
    pub color: [[f32; 4]; 2],
    /// `[deband (0/1), cas_sharpening (0..=1), anime_clean_sharp (0/1), oled_dim (0..=1)]`.
    pub mastering: [f32; 4],
    /// `[still_fx_mode (0..=4), time_secs, cursor_nx (0..=1), cursor_ny (0..=1)]`.
    pub fx_params: [f32; 4],
}

impl Default for VideoUniforms {
    fn default() -> Self {
        Self {
            screen_size: [1920.0, 1080.0],
            video_size: [1920.0, 1080.0],
            scaling_mode: 0,
            pixel_format: 0,
            brightness: 1.0,
            contrast: 1.0,
            saturation: 1.0,
            blur_radius: 0.0,
            loop_fade: 1.0,
            framing: crate::config::Framing::default().uniform(),
            color: super::video::VideoColor::default().0,
            _pad: 0.0,
            mastering: [0.0; 4],
            fx_params: [0.0, 0.0, 0.5, 0.5],
        }
    }
}

/// Sanitize and clamp GPU visual adjustment parameters (`brightness`, `contrast`, `saturation`, `blur`).
pub fn clamp_visual_params(
    brightness: f32,
    contrast: f32,
    saturation: f32,
    blur: f32,
) -> (f32, f32, f32, f32) {
    let b = if brightness.is_finite() {
        brightness.clamp(MIN_BRIGHTNESS, MAX_BRIGHTNESS)
    } else {
        1.0
    };
    let c = if contrast.is_finite() {
        contrast.clamp(MIN_CONTRAST, MAX_CONTRAST)
    } else {
        1.0
    };
    let s = if saturation.is_finite() {
        saturation.clamp(MIN_SATURATION, MAX_SATURATION)
    } else {
        1.0
    };
    let bl = if blur.is_finite() {
        blur.clamp(MIN_BLUR, MAX_BLUR)
    } else {
        0.0
    };
    (b, c, s, bl)
}

/// CPU mirror of the WGSL visual grade (`contrast`, BT.709 luma-preserving `saturation`, `brightness`).
/// Used for static boot-frame sync and deterministic unit testing of shader math.
pub fn apply_visual_grade_cpu(
    rgb: [f32; 3],
    brightness: f32,
    contrast: f32,
    saturation: f32,
) -> [f32; 3] {
    let (b, c, s, _) = clamp_visual_params(brightness, contrast, saturation, 0.0);
    let mut out = [
        ((rgb[0] - 0.5) * c + 0.5).clamp(0.0, 1.0),
        ((rgb[1] - 0.5) * c + 0.5).clamp(0.0, 1.0),
        ((rgb[2] - 0.5) * c + 0.5).clamp(0.0, 1.0),
    ];
    let luma = out[0] * 0.2126 + out[1] * 0.7152 + out[2] * 0.0722;
    for ch in &mut out {
        *ch = ((luma + (*ch - luma) * s).clamp(0.0, 1.0) * b).clamp(0.0, 1.0);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uniforms_are_16_byte_aligned_with_visual_defaults() {
        assert_eq!(std::mem::size_of::<ShaderUniforms>(), 320);
        assert_eq!(std::mem::size_of::<ShaderUniforms>() % 16, 0);
        assert_eq!(std::mem::size_of::<VideoUniforms>(), 128);
        assert_eq!(std::mem::size_of::<VideoUniforms>() % 16, 0);

        let su = ShaderUniforms::default();
        assert!((su.i_resolution[3] - 1.0).abs() < f32::EPSILON);
        assert_eq!(su.i_audio_levels, [1.0, 1.0, 0.0, 1.0]);

        let vu = VideoUniforms::default();
        assert!((vu.brightness - 1.0).abs() < f32::EPSILON);
        assert!((vu.contrast - 1.0).abs() < f32::EPSILON);
        assert!((vu.saturation - 1.0).abs() < f32::EPSILON);
        assert!((vu.blur_radius - 0.0).abs() < f32::EPSILON);
        assert!((vu.loop_fade - 1.0).abs() < f32::EPSILON);
    }

    #[test]
    fn visual_grade_math_preserves_luma_and_clamps_safely() {
        // Identity pass keeps color unchanged
        let id = apply_visual_grade_cpu([0.2, 0.6, 0.9], 1.0, 1.0, 1.0);
        assert!((id[0] - 0.2).abs() < 1e-5 && (id[1] - 0.6).abs() < 1e-5 && (id[2] - 0.9).abs() < 1e-5);

        // Zero saturation produces exact BT.709 grayscale luma across RGB
        let gray = apply_visual_grade_cpu([0.8, 0.3, 0.1], 1.0, 1.0, 0.0);
        let expected_luma = 0.8 * 0.2126 + 0.3 * 0.7152 + 0.1 * 0.0722;
        assert!((gray[0] - expected_luma).abs() < 1e-5);
        assert!((gray[1] - expected_luma).abs() < 1e-5);
        assert!((gray[2] - expected_luma).abs() < 1e-5);

        // Non-finite inputs clamp cleanly without NaN
        let (b, c, s, bl) = clamp_visual_params(f32::NAN, f32::INFINITY, -5.0, 42.0);
        assert!((b - 1.0).abs() < 1e-5 && (c - 1.0).abs() < 1e-5);
        assert!((s - 0.0).abs() < 1e-5 && (bl - 10.0).abs() < 1e-5);
        let graded = apply_visual_grade_cpu([0.9, 0.5, 0.1], 0.5, 1.5, 2.0);
        assert!(graded.iter().all(|v| v.is_finite() && *v >= 0.0 && *v <= 1.0));
    }
}
