use bytemuck::{Pod, Zeroable};

/// Std140-aligned uniform buffer shared across all built-in WGSL showcase shaders.
/// Total size: 16*4 + 16*16 = 320 bytes (strictly 16-byte aligned).
#[repr(C)]
#[derive(Debug, Clone, Copy, Pod, Zeroable)]
pub struct ShaderUniforms {
    /// `.xyz` = `(width, height, aspect_ratio)`, `.w` = reserved flags
    pub i_resolution: [f32; 4],
    /// `.x` = elapsed time (sec), `.y` = frame delta (sec), `.z` = frame counter as f32, `.w` = audio sensitivity
    pub i_time_params: [f32; 4],
    /// `.xy` = cursor in surface pixels (bottom-left origin), `.zw` = normalized cursor [0..1]
    pub i_mouse: [f32; 4],
    /// `.x` = bass [0..1], `.y` = mid [0..1], `.z` = high [0..1], `.w` = overall energy [0..1]
    pub i_audio_levels: [f32; 4],
    /// 64 logarithmic FFT bands packed into 16 `vec4<f32>` entries for strict std140 compliance.
    pub i_audio: [[f32; 4]; 16],
}

impl Default for ShaderUniforms {
    fn default() -> Self {
        Self {
            i_resolution: [1920.0, 1080.0, 1920.0 / 1080.0, 0.0],
            i_time_params: [0.0, 1.0 / 60.0, 0.0, 1.0],
            i_mouse: [960.0, 540.0, 0.5, 0.5],
            i_audio_levels: [0.0; 4],
            i_audio: [[0.0; 4]; 16],
        }
    }
}

impl ShaderUniforms {
    pub fn set_audio_bands(&mut self, bands: &[f32; 64], bass: f32, mid: f32, high: f32) {
        for (i, chunk) in bands.chunks_exact(4).enumerate() {
            self.i_audio[i] = [chunk[0], chunk[1], chunk[2], chunk[3]];
        }
        let overall = (bass * 0.45 + mid * 0.35 + high * 0.20).clamp(0.0, 1.5);
        self.i_audio_levels = [bass, mid, high, overall];
    }
}

/// Uniform buffer for the hardware-accelerated video presentation shader (`shaders/video_blit.wgsl`).
#[repr(C)]
#[derive(Debug, Clone, Copy, Pod, Zeroable)]
pub struct VideoUniforms {
    pub screen_size: [f32; 2],
    pub video_size: [f32; 2],
    pub scaling_mode: u32,
    /// `0` = BGRA (`Bgra8Unorm`), `1` = native NV12 (`R8Unorm` Y + `Rg8Unorm` UV with GPU BT.709).
    pub pixel_format: u32,
    pub _pad: [u32; 2],
}

impl Default for VideoUniforms {
    fn default() -> Self {
        Self {
            screen_size: [1920.0, 1080.0],
            video_size: [1920.0, 1080.0],
            scaling_mode: 0,
            pixel_format: 0,
            _pad: [0; 2],
        }
    }
}
