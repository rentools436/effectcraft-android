//! Panic-guarded **Velato** Lottie JSON pre-flight validation layer.
//!
//! Runs `velato::Composition::from_slice` inside `std::panic::catch_unwind` with
//! `default-features = false` (no duplicate `vello`/`wgpu` stack) before passing
//! valid Lottie files through EffectCraft's existing built-in `file.import`.

use std::path::Path;

#[derive(Clone, Debug)]
pub struct LottieSummary {
    pub width: usize,
    pub height: usize,
    pub frame_rate: f64,
    pub start_frame: f64,
    pub end_frame: f64,
    pub layers: usize,
    pub assets: usize,
    pub images: usize,
}

impl LottieSummary {
    pub fn format_short(&self) -> String {
        let duration_s = if self.frame_rate > 0.0 {
            (self.end_frame - self.start_frame).max(0.0) / self.frame_rate
        } else {
            0.0
        };
        format!(
            "{}×{} @ {:.1} fps • {:.2}s • {} layers • {} assets • {} images",
            self.width, self.height, self.frame_rate, duration_s, self.layers, self.assets, self.images,
        )
    }
}

/// Validates raw Lottie JSON bytes without allowing parser panics to crash the app.
pub fn validate_lottie_bytes(bytes: &[u8]) -> Result<LottieSummary, String> {
    let parsed = std::panic::catch_unwind(|| velato::Composition::from_slice(bytes));
    match parsed {
        Ok(Ok(comp)) => Ok(LottieSummary {
            width: comp.width,
            height: comp.height,
            frame_rate: comp.frame_rate,
            start_frame: comp.frames.start,
            end_frame: comp.frames.end,
            layers: comp.layers.len(),
            assets: comp.assets.len(),
            images: comp.images.len(),
        }),
        Ok(Err(err)) => Err(format!("velato rejected Lottie JSON: {err}")),
        Err(_) => Err("velato parser panicked while reading Lottie JSON (blocked safely)".to_owned()),
    }
}

/// Reads and validates a Lottie `.json` file on disk before importing into EffectCraft.
pub fn validate_lottie_file(path: &Path) -> Result<LottieSummary, String> {
    let meta = std::fs::metadata(path).map_err(|e| format!("cannot stat {}: {e}", path.display()))?;
    const MAX_LOTTIE_BYTES: u64 = 16 * 1024 * 1024;
    if meta.len() > MAX_LOTTIE_BYTES {
        return Err(format!("Lottie JSON exceeds 16 MiB mobile safety limit ({} bytes)", meta.len()));
    }
    let bytes = std::fs::read(path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    validate_lottie_bytes(&bytes)
}
