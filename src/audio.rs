//! Audio capture via CoreAudio (through cpal). Samples are downmixed to mono
//! and written into a ring buffer that the render loop reads from.

use anyhow::{anyhow, Context, Result};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, Sample, SampleFormat, SizedSample};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Fixed-size circular buffer holding the most recent mono samples.
pub struct Ring {
    data: Vec<f32>,
    pos: usize,
}

impl Ring {
    pub(crate) fn new(capacity: usize) -> Self {
        Self { data: vec![0.0; capacity], pos: 0 }
    }

    #[inline]
    pub(crate) fn push(&mut self, s: f32) {
        self.data[self.pos] = s;
        self.pos = (self.pos + 1) % self.data.len();
    }

    /// Copy the newest `out.len()` samples into `out`, oldest first.
    pub fn snapshot(&self, out: &mut [f32]) {
        let cap = self.data.len();
        let n = out.len().min(cap);
        let start = (self.pos + cap - n) % cap;
        for (i, o) in out.iter_mut().take(n).enumerate() {
            *o = self.data[(start + i) % cap];
        }
    }
}

/// Keeps the capture running; dropping it stops capture.
#[allow(dead_code)]
enum Source {
    Input(cpal::Stream),
    System(crate::tap::SystemTap),
    /// Momentary state while the tap is replaced.
    Detached,
    /// The last rebuild failed; `retry_at` says when to try again.
    Retrying,
}

pub struct Capture {
    source: Source,
    pub ring: Arc<Mutex<Ring>>,
    pub sample_rate: u32,
    /// When set, rebuild the system tap at this time (after a failed attempt
    /// or a manual reconnect).
    retry_at: Option<Instant>,
}

pub fn list_devices() -> Result<()> {
    let host = cpal::default_host();
    let default = host.default_input_device().and_then(|d| d.name().ok());
    println!("System audio (default, via CoreAudio process tap)\n");
    println!("Input devices (use -d <name>):");
    for dev in host.input_devices()? {
        let name = dev.name().unwrap_or_else(|_| "<unknown>".into());
        let marker = if Some(&name) == default.as_ref() { " (default)" } else { "" };
        let cfg = dev
            .default_input_config()
            .map(|c| format!("{} ch, {} Hz", c.channels(), c.sample_rate().0))
            .unwrap_or_else(|_| "unavailable".into());
        println!("  {name}{marker}  [{cfg}]");
    }
    Ok(())
}

impl Capture {
    /// Capture everything the Mac is playing (macOS 14.2+).
    pub fn start_system(ring_capacity: usize) -> Result<Self> {
        let ring = Arc::new(Mutex::new(Ring::new(ring_capacity)));
        let tap = crate::tap::SystemTap::start(ring.clone()).context(
            "could not start system audio capture; use -d <device> to visualize an input instead",
        )?;
        let sample_rate = tap.sample_rate;
        Ok(Self { source: Source::System(tap), ring, sample_rate, retry_at: None })
    }

    /// Ask for the system tap to be rebuilt on the next `maintain` call.
    pub fn reconnect(&mut self) {
        if matches!(self.source, Source::System(_)) {
            self.retry_at = Some(Instant::now());
        }
    }

    /// Call once per frame. Rebuilds the system tap after the output device
    /// changes (headphones, AirPods, HDMI...). Returns true when the sample
    /// rate changed, so the analyzer must be updated.
    pub fn maintain(&mut self) -> bool {
        let due = match (&self.source, self.retry_at) {
            (Source::Input(_), _) => false,
            (_, Some(t)) => Instant::now() >= t,
            (Source::System(tap), None) => tap.changed(),
            _ => false,
        };
        if !due {
            return false;
        }
        // Tear down the old tap first so its IOProc stops writing to the ring.
        self.source = Source::Detached;
        match crate::tap::SystemTap::start(self.ring.clone()) {
            Ok(tap) => {
                let old = std::mem::replace(&mut self.sample_rate, tap.sample_rate);
                self.source = Source::System(tap);
                self.retry_at = None;
                old != self.sample_rate
            }
            Err(_) => {
                // The new device may still be coming up; try again shortly.
                self.source = Source::Retrying;
                self.retry_at = Some(Instant::now() + Duration::from_millis(500));
                false
            }
        }
    }

    /// Open an input device. `wanted` is a case-insensitive substring of the
    /// device name; with `None`, the system default input is used.
    pub fn start(wanted: Option<&str>, ring_capacity: usize) -> Result<Self> {
        let host = cpal::default_host();
        let device = match wanted {
            Some(w) => {
                let w = w.to_lowercase();
                host.input_devices()?
                    .find(|d| d.name().map(|n| n.to_lowercase().contains(&w)).unwrap_or(false))
                    .ok_or_else(|| anyhow!("no input device matching {w:?} (try --list)"))?
            }
            None => host
                .default_input_device()
                .context("no default input device")?,
        };
        let supported = device
            .default_input_config()
            .with_context(|| format!("cannot query input device config"))?;
        let sample_rate = supported.sample_rate().0;
        let format = supported.sample_format();
        let config: cpal::StreamConfig = supported.into();

        let ring = Arc::new(Mutex::new(Ring::new(ring_capacity)));
        let stream = match format {
            SampleFormat::F32 => build::<f32>(&device, &config, ring.clone()),
            SampleFormat::I16 => build::<i16>(&device, &config, ring.clone()),
            SampleFormat::I32 => build::<i32>(&device, &config, ring.clone()),
            SampleFormat::U16 => build::<u16>(&device, &config, ring.clone()),
            other => Err(anyhow!("unsupported sample format {other:?}")),
        }?;
        stream.play().context("failed to start audio stream")?;

        Ok(Self { source: Source::Input(stream), ring, sample_rate, retry_at: None })
    }
}

fn build<T>(
    device: &cpal::Device,
    config: &cpal::StreamConfig,
    ring: Arc<Mutex<Ring>>,
) -> Result<cpal::Stream>
where
    T: SizedSample,
    f32: FromSample<T>,
{
    let channels = config.channels.max(1) as usize;
    let inv = 1.0 / channels as f32;
    let stream = device.build_input_stream(
        config,
        move |data: &[T], _: &cpal::InputCallbackInfo| {
            if let Ok(mut r) = ring.lock() {
                for frame in data.chunks_exact(channels) {
                    let sum: f32 = frame.iter().map(|&s| f32::from_sample(s)).sum();
                    r.push(sum * inv);
                }
            }
        },
        // Printing would corrupt the TUI; a dead stream just shows flat bars.
        |_err| {},
        None,
    )?;
    Ok(stream)
}
