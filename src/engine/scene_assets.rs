use super::{CpuTexture, MAX_GLTF_NODE_DEPTH};
use crate::engine::local_files::{inside, read_small};
use anyhow::{Context, Result, ensure};
use std::path::Path;

const MIB: u64 = 1024 * 1024;

fn resource(base: &Path, uri: &str, remaining: u64) -> Result<Vec<u8>> {
    if uri.starts_with("data:") {
        ensure!(
            uri.len() as u64 <= remaining.saturating_mul(2) + 256,
            "Embedded resource too large"
        );
        let data = gltf::buffer::Data::from_source(gltf::buffer::Source::Uri(uri), None)?.0;
        ensure!(
            data.len() as u64 <= remaining,
            "Embedded resource too large"
        );
        return Ok(data);
    }
    let decoded = crate::engine::webview3d::percent_decode(uri);
    let path = base.join(&decoded);
    ensure!(
        !decoded.contains(':') && !decoded.starts_with(['/', '\\']) && inside(base, &path),
        "Scene resource outside the model directory"
    );
    Ok(read_small(&path, remaining)?)
}

#[derive(Default)]
pub(super) struct Budget {
    nodes: usize,
    primitives: usize,
    vertices: usize,
    indices: usize,
}
impl Budget {
    pub(super) fn visit(&mut self, depth: usize) -> Result<()> {
        self.nodes += 1;
        ensure!(
            self.nodes <= 32768 && depth < MAX_GLTF_NODE_DEPTH,
            "Scene hierarchy limit exceeded"
        );
        Ok(())
    }
    pub(super) fn charge(&mut self, vertices: usize, indices: usize) -> Result<()> {
        self.primitives += 1;
        self.vertices = self.vertices.saturating_add(vertices);
        self.indices = self.indices.saturating_add(indices);
        ensure!(
            self.primitives <= 8192 && self.vertices <= 3_000_000 && self.indices <= 9_000_000,
            "Mesh budget exceeded"
        );
        Ok(())
    }
}

pub(super) fn load(
    path: &Path,
) -> Result<(gltf::Document, Vec<gltf::buffer::Data>, Vec<CpuTexture>)> {
    let base = path.parent().context("Missing scene directory")?;
    let bytes = read_small(path, 128 * MIB)?;
    let gltf::Gltf { document, mut blob } = gltf::Gltf::from_slice(&bytes)?;
    drop(bytes);
    let mut remaining = 192 * MIB;
    let mut buffers = Vec::new();
    for buf in document.buffers() {
        ensure!(
            buf.length() as u64 <= remaining && buffers.len() < 512,
            "Buffer budget exceeded"
        );
        let data = match buf.source() {
            gltf::buffer::Source::Bin => blob.take().context("Missing binary buffer")?,
            gltf::buffer::Source::Uri(uri) => resource(base, uri, remaining)?,
        };
        ensure!(
            data.len() >= buf.length() && data.len() as u64 <= remaining,
            "Invalid buffer length"
        );
        remaining -= data.len() as u64;
        buffers.push(gltf::buffer::Data(data));
    }
    for view in document.views() {
        ensure!(
            view.offset()
                .checked_add(view.length())
                .is_some_and(|end| end <= view.buffer().length()),
            "Invalid buffer view"
        );
    }
    for a in document.accessors() {
        ensure!(
            (1..=9_000_000).contains(&a.count()),
            "Invalid accessor count"
        );
        if let Some(view) = a.view() {
            let stride = view.stride().unwrap_or(a.size());
            ensure!(
                stride >= a.size()
                    && (a.count() - 1)
                        .checked_mul(stride)
                        .and_then(|n| n.checked_add(a.offset()))
                        .and_then(|n| n.checked_add(a.size()))
                        .is_some_and(|end| end <= view.length()),
                "Invalid accessor range"
            );
        }
        if let Some(sparse) = a.sparse() {
            ensure!(sparse.count() <= a.count(), "Invalid sparse count");
        }
    }
    let mut textures = Vec::new();
    let mut pixels = 48 * 1024 * 1024u64;
    for image in document.images() {
        ensure!(textures.len() < 128, "Too many textures");
        let owned;
        let data = match image.source() {
            gltf::image::Source::Uri { uri, .. } => {
                owned = resource(base, uri, 32 * MIB)?;
                &owned[..]
            }
            gltf::image::Source::View { view, .. } => {
                ensure!(view.length() as u64 <= 32 * MIB, "Texture too large");
                &buffers[view.buffer().index()].0[view.offset()..view.offset() + view.length()]
            }
        };
        let rgba = crate::engine::thumbnail::decode_limited(data, pixels)?.into_rgba8();
        let (width, height) = rgba.dimensions();
        pixels -= u64::from(width) * u64::from(height);
        textures.push(CpuTexture {
            width,
            height,
            rgba: rgba.into_raw(),
        });
    }
    Ok((document, buffers, textures))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn model_resources_are_local_and_bounded() {
        let dir = std::env::temp_dir();
        for path in [
            "../image.png",
            "%2e%2e/image.png",
            "C:/asset.png",
            "https://example.com/model.bin",
            "asset:stream",
        ] {
            assert!(resource(&dir, path, 32).is_err());
        }
        assert!(resource(&dir, "data:application/octet-stream;base64,AQIDBA==", 3).is_err());
        assert_eq!(
            resource(&dir, "data:application/octet-stream;base64,AQIDBA==", 4).unwrap(),
            [1, 2, 3, 4]
        );
    }
    #[test]
    fn scene_work_is_bounded_even_for_repeated_instances() {
        let mut b = Budget::default();
        b.charge(2_000_000, 3_000_000).unwrap();
        assert!(b.charge(2_000_000, 3_000_000).is_err());
        assert!(b.visit(MAX_GLTF_NODE_DEPTH).is_err());
        assert!(Budget::default().charge(3, usize::MAX).is_err());
    }
}
