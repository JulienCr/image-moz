//! Peak envelope of a sound, and the waveform drawn from it.

use image::{Rgba, RgbaImage};

/// Size of the image drawn for an audio file, known without reading the file.
pub const WAVEFORM_SIZE: (u32, u32) = (1024, 512);

/// Mid-tone that stays legible on both the light and the dark tile backgrounds.
const WAVEFORM_COLOR: [u8; 3] = [84, 130, 210];
/// Samples (not frames) folded into one peak entry at first; doubled when the list grows.
const PEAK_CHUNK: usize = 512;
const PEAK_LIMIT: usize = 1 << 15;

/// Running (min, max) over fixed-size runs of samples, compacted as the file grows.
pub struct Peaks {
    runs: Vec<(f32, f32)>,
    run_len: usize,
    open: (f32, f32),
    filled: usize,
}

impl Default for Peaks {
    fn default() -> Self {
        Self { runs: Vec::new(), run_len: PEAK_CHUNK, open: (0.0, 0.0), filled: 0 }
    }
}

impl Peaks {
    pub fn is_empty(&self) -> bool {
        self.runs.is_empty() && self.filled == 0
    }

    pub fn add(&mut self, samples: impl Iterator<Item = f32>) {
        for value in samples.filter(|v| v.is_finite()) {
            let value = value.clamp(-1.0, 1.0);
            self.open = if self.filled == 0 { (value, value) } else { (self.open.0.min(value), self.open.1.max(value)) };
            self.filled += 1;
            if self.filled == self.run_len {
                self.close_run();
            }
        }
    }

    fn close_run(&mut self) {
        self.runs.push(self.open);
        self.filled = 0;
        if self.runs.len() >= PEAK_LIMIT {
            self.runs = self.runs.chunks(2).map(|p| p.iter().fold(p[0], |a, b| (a.0.min(b.0), a.1.max(b.1)))).collect();
            self.run_len *= 2;
        }
    }

    pub fn finish(mut self) -> Vec<(f32, f32)> {
        if self.filled > 0 {
            self.close_run();
        }
        self.runs
    }
}

/// Mirrored bars, one per column; a thin line stays at the centre where it is silent.
pub fn draw_waveform(runs: &[(f32, f32)]) -> RgbaImage {
    let (width, height) = WAVEFORM_SIZE;
    let [r, g, b] = WAVEFORM_COLOR;
    // Same colour at alpha 0, so that scaling the image down does not darken the edges.
    let mut image = RgbaImage::from_pixel(width, height, Rgba([r, g, b, 0]));
    let centre = height / 2;
    for x in 0..width {
        let first = x as usize * runs.len() / width as usize;
        let last = ((x as usize + 1) * runs.len() / width as usize).max(first + 1).min(runs.len());
        let peak = runs
            .get(first..last)
            .unwrap_or(&[])
            .iter()
            .fold(0.0f32, |acc, (lo, hi)| acc.max(lo.abs()).max(hi.abs()));
        let half = ((peak * (centre - 2) as f32).round() as u32).clamp(1, centre - 1);
        for y in centre - half..centre + half {
            image.put_pixel(x, y, Rgba([r, g, b, 255]));
        }
    }
    image
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn silence_and_empty_input_still_draw_a_line() {
        for runs in [&[][..], &[(0.0, 0.0)][..]] {
            let image = draw_waveform(runs);
            for x in [0, 511, 1023] {
                let opaque: Vec<u32> = (0..WAVEFORM_SIZE.1).filter(|&y| image.get_pixel(x, y).0[3] == 255).collect();
                assert_eq!(opaque, [255, 256]);
            }
        }
    }

    #[test]
    fn peaks_stay_bounded_and_keep_the_loudest_sample() {
        let mut peaks = Peaks::default();
        let total = PEAK_CHUNK * PEAK_LIMIT * 3;
        peaks.add((0..total).map(|i| if i == total / 3 { 0.9 } else { 0.1 }));
        let runs = peaks.finish();
        assert!(runs.len() < PEAK_LIMIT);
        assert!(runs.iter().any(|r| r.1 == 0.9));
    }
}
