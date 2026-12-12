//! Spectrum analysis: windowed FFT -> log-spaced bands -> auto-sensitivity
//! -> gravity falloff, roughly following cava's processing chain.

use rustfft::{num_complex::Complex, Fft, FftPlanner};
use std::sync::Arc;

pub struct Analyzer {
    n: usize,
    sample_rate: f32,
    low_hz: f32,
    high_hz: f32,
    requested_high_hz: f32,
    fft: Arc<dyn Fft<f32>>,
    window: Vec<f32>,
    buf: Vec<Complex<f32>>,
    scratch: Vec<Complex<f32>>,
    bands: Vec<(usize, usize)>,
    weights: Vec<f32>,
    level: Vec<f32>,
    fall: Vec<f32>,
    display: Vec<f32>,
    sens: f32,
    gravity: f32,
    pub monstercat: bool,
}

impl Analyzer {
    pub fn new(n: usize, sample_rate: f32, low_hz: f32, high_hz: f32, fps: f32) -> Self {
        let fft = FftPlanner::new().plan_fft_forward(n);
        let scratch = vec![Complex::default(); fft.get_inplace_scratch_len()];
        let window = (0..n)
            .map(|i| 0.5 - 0.5 * (std::f32::consts::TAU * i as f32 / (n - 1) as f32).cos())
            .collect();
        // Falloff acceleration tuned at 60 fps; scale so speed is fps-independent.
        let gravity = 0.0035 * (60.0 / fps).powi(2);
        Self {
            n,
            sample_rate,
            low_hz,
            high_hz: high_hz.min(sample_rate / 2.0),
            requested_high_hz: high_hz,
            fft,
            window,
            buf: vec![Complex::default(); n],
            scratch,
            bands: Vec::new(),
            weights: Vec::new(),
            level: Vec::new(),
            fall: Vec::new(),
            display: Vec::new(),
            sens: 2.0,
            gravity,
            monstercat: false,
        }
    }

    /// Follow a capture sample-rate change, keeping the current bar count.
    pub fn set_sample_rate(&mut self, sample_rate: f32) {
        self.sample_rate = sample_rate;
        self.high_hz = self.requested_high_hz.min(sample_rate / 2.0);
        self.set_bars(self.level.len());
    }

    /// Recompute band edges for `count` bars (call on start and on resize).
    pub fn set_bars(&mut self, count: usize) {
        let count = count.max(1);
        let half = self.n / 2;
        let bin_hz = self.sample_rate / self.n as f32;
        let ratio = self.high_hz / self.low_hz;
        self.bands.clear();
        self.weights.clear();
        let mut prev_end = 1; // skip the DC bin
        for i in 0..count {
            let f0 = self.low_hz * ratio.powf(i as f32 / count as f32);
            let f1 = self.low_hz * ratio.powf((i + 1) as f32 / count as f32);
            // Keep bands distinct so neighbouring bass bars don't mirror each other.
            let s = ((f0 / bin_hz) as usize).max(prev_end).min(half - 1);
            let e = ((f1 / bin_hz).ceil() as usize).max(s + 1).min(half);
            prev_end = e;
            self.bands.push((s, e));
            // Music energy falls with frequency; tilt so the treble is visible.
            let centre = (s + e) as f32 * 0.5 * bin_hz;
            self.weights.push((centre / self.low_hz).sqrt());
        }
        self.level = vec![0.0; count];
        self.fall = vec![0.0; count];
        self.display = vec![0.0; count];
    }

    /// Analyse the newest `n` samples and return bar heights in `0.0..=1.0`.
    pub fn process(&mut self, samples: &[f32]) -> &[f32] {
        for (i, c) in self.buf.iter_mut().enumerate() {
            *c = Complex::new(samples.get(i).copied().unwrap_or(0.0) * self.window[i], 0.0);
        }
        self.fft.process_with_scratch(&mut self.buf, &mut self.scratch);

        let norm = 2.0 / self.n as f32;
        let mut silent = true;
        let mut overshoot = false;

        for (b, &(s, e)) in self.bands.iter().enumerate() {
            let sum: f32 = self.buf[s..e].iter().map(|c| c.norm()).sum();
            let raw = sum / (e - s) as f32 * norm * self.weights[b];
            if raw > 1e-5 {
                silent = false;
            }
            let target = raw.sqrt() * self.sens;

            let prev = self.level[b];
            let v = if target >= prev {
                self.fall[b] = 0.0;
                prev + (target - prev) * 0.7
            } else {
                self.fall[b] += self.gravity;
                (prev - self.fall[b]).max(target)
            };
            if v > 1.0 {
                overshoot = true;
            }
            self.level[b] = v.clamp(0.0, 1.0);
        }

        // Auto-sensitivity: back off quickly when clipping, creep up otherwise.
        if overshoot {
            self.sens *= 0.97;
        } else if !silent {
            self.sens *= 1.002;
        }
        self.sens = self.sens.clamp(1e-3, 1e4);

        self.display.copy_from_slice(&self.level);
        if self.monstercat {
            monstercat(&mut self.display);
        }
        &self.display
    }
}

/// Smooth peaks into their neighbours, like cava's "monstercat" filter.
fn monstercat(bars: &mut [f32]) {
    const FACTOR: f32 = 1.5;
    let n = bars.len();
    for z in 0..n {
        let mut decay = bars[z];
        for m in (0..z).rev() {
            decay /= FACTOR;
            if bars[m] >= decay { break; }
            bars[m] = decay;
        }
        let mut decay = bars[z];
        for m in z + 1..n {
            decay /= FACTOR;
            if bars[m] >= decay { break; }
            bars[m] = decay;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn peak_bar(freq: f32) -> (usize, f32) {
        let (n, sr) = (4096, 48_000.0);
        let mut a = Analyzer::new(n, sr, 50.0, 12_000.0, 60.0);
        a.set_bars(40);
        let samples: Vec<f32> = (0..n)
            .map(|i| 0.5 * (std::f32::consts::TAU * freq * i as f32 / sr).sin())
            .collect();
        let mut bars = Vec::new();
        for _ in 0..120 {
            bars = a.process(&samples).to_vec();
        }
        let (i, &v) = bars
            .iter()
            .enumerate()
            .max_by(|x, y| x.1.total_cmp(y.1))
            .unwrap();
        (i, v)
    }

    #[test]
    fn tones_land_in_increasing_bars_and_scale_to_full_height() {
        let (lo, lo_v) = peak_bar(100.0);
        let (mid, _) = peak_bar(1_000.0);
        let (hi, _) = peak_bar(8_000.0);
        assert!(lo < mid && mid < hi, "bars {lo} {mid} {hi}");
        assert!(lo_v > 0.8, "autosens should bring peak near top, got {lo_v}");
    }

    #[test]
    fn silence_stays_flat() {
        let mut a = Analyzer::new(4096, 48_000.0, 50.0, 12_000.0, 60.0);
        a.set_bars(40);
        let zeros = vec![0.0; 4096];
        for _ in 0..60 {
            assert!(a.process(&zeros).iter().all(|&v| v == 0.0));
        }
    }
}
