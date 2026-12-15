use std::{
    collections::VecDeque,
    sync::{
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
        mpsc, Arc, Mutex,
    },
    thread::JoinHandle,
};

use cpal::{
    traits::{DeviceTrait, HostTrait, StreamTrait},
    SampleFormat, Stream, StreamConfig,
};

struct AudioShared {
    samples: Mutex<VecDeque<f32>>,
    consumed_frames: AtomicU64,
    volume_bits: AtomicU32,
    muted: AtomicBool,
    paused: AtomicBool,
}

pub struct AudioOutput {
    shared: Arc<AudioShared>,
    sample_rate: u32,
    has_device: bool,
    stop_tx: Option<mpsc::Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for AudioOutput {
    fn drop(&mut self) {
        if let Some(tx) = self.stop_tx.take() {
            let _ = tx.send(());
        }
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

impl AudioOutput {
    pub fn try_open(initial_volume: f32, initial_muted: bool) -> Self {
        let shared = Arc::new(AudioShared {
            samples: Mutex::new(VecDeque::with_capacity(48_000 * 4)),
            consumed_frames: AtomicU64::new(0),
            volume_bits: AtomicU32::new(initial_volume.clamp(0.0, 1.0).to_bits()),
            muted: AtomicBool::new(initial_muted),
            paused: AtomicBool::new(true),
        });

        let (ready_tx, ready_rx) = mpsc::channel::<Option<u32>>();
        let (stop_tx, stop_rx) = mpsc::channel::<()>();
        let thread_shared = Arc::clone(&shared);
        let handle = std::thread::Builder::new()
            .name("aov-audio".into())
            .spawn(move || {
                let built = Self::build_stream(thread_shared);
                match built {
                    Some((stream, rate)) => {
                        let _ = ready_tx.send(Some(rate));
                        let _ = stop_rx.recv();
                        drop(stream);
                    }
                    None => {
                        let _ = ready_tx.send(None);
                    }
                }
            })
            .ok();

        let opened_rate = ready_rx.recv().ok().flatten();
        match opened_rate {
            Some(sample_rate) => Self {
                shared,
                sample_rate,
                has_device: true,
                stop_tx: Some(stop_tx),
                thread: handle,
            },
            None => {
                if let Some(h) = handle {
                    let _ = h.join();
                }
                Self {
                    shared,
                    sample_rate: 48_000,
                    has_device: false,
                    stop_tx: None,
                    thread: None,
                }
            }
        }
    }

    fn build_stream(shared: Arc<AudioShared>) -> Option<(Stream, u32)> {
        let host = cpal::default_host();
        let device = host.default_output_device()?;
        let supported = device.default_output_config().ok()?;
        let sample_rate = supported.sample_rate().0;
        let channels = supported.channels().max(1) as usize;
        let sample_format = supported.sample_format();
        let config: StreamConfig = supported.into();

        let stream = match sample_format {
            SampleFormat::F32 => {
                let state = Arc::clone(&shared);
                device
                    .build_output_stream(
                        &config,
                        move |data: &mut [f32], _| fill_f32(data, channels, &state),
                        |_| {},
                        None,
                    )
                    .ok()?
            }
            SampleFormat::I16 => {
                let state = Arc::clone(&shared);
                device
                    .build_output_stream(
                        &config,
                        move |data: &mut [i16], _| {
                            let mut tmp = vec![0.0_f32; data.len()];
                            fill_f32(&mut tmp, channels, &state);
                            for (dst, src) in data.iter_mut().zip(tmp) {
                                *dst = (src.clamp(-1.0, 1.0) * i16::MAX as f32) as i16;
                            }
                        },
                        |_| {},
                        None,
                    )
                    .ok()?
            }
            SampleFormat::U16 => {
                let state = Arc::clone(&shared);
                device
                    .build_output_stream(
                        &config,
                        move |data: &mut [u16], _| {
                            let mut tmp = vec![0.0_f32; data.len()];
                            fill_f32(&mut tmp, channels, &state);
                            for (dst, src) in data.iter_mut().zip(tmp) {
                                *dst =
                                    ((src.clamp(-1.0, 1.0) * 0.5 + 0.5) * u16::MAX as f32) as u16;
                            }
                        },
                        |_| {},
                        None,
                    )
                    .ok()?
            }
            _ => return None,
        };
        stream.play().ok()?;
        Some((stream, sample_rate))
    }

    pub fn has_device(&self) -> bool {
        self.has_device
    }

    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    pub fn set_volume(&self, volume: f32, muted: bool) {
        self.shared
            .volume_bits
            .store(volume.clamp(0.0, 1.0).to_bits(), Ordering::Relaxed);
        self.shared.muted.store(muted, Ordering::Relaxed);
    }

    pub fn set_paused(&self, paused: bool) {
        self.shared.paused.store(paused, Ordering::Relaxed);
    }

    pub fn reset(&self) {
        self.shared.samples.lock().unwrap().clear();
        self.shared.consumed_frames.store(0, Ordering::Relaxed);
    }

    pub fn push_stereo_f32(&self, interleaved: &[f32]) {
        let mut queue = self.shared.samples.lock().unwrap();
        let max_samples = self.sample_rate as usize * 4;
        if queue.len() > max_samples {
            let drain = queue.len() - max_samples;
            queue.drain(..drain);
        }
        queue.extend(interleaved.iter().copied());
    }

    pub fn queued_frames(&self) -> usize {
        self.shared.samples.lock().unwrap().len() / 2
    }

    pub fn played_seconds(&self) -> f64 {
        self.shared.consumed_frames.load(Ordering::Relaxed) as f64 / self.sample_rate.max(1) as f64
    }
}

fn fill_f32(out: &mut [f32], out_channels: usize, state: &AudioShared) {
    if state.paused.load(Ordering::Relaxed) {
        out.fill(0.0);
        return;
    }
    let muted = state.muted.load(Ordering::Relaxed);
    let gain = if muted {
        0.0
    } else {
        f32::from_bits(state.volume_bits.load(Ordering::Relaxed))
    };
    let mut queue = state.samples.lock().unwrap();
    let mut frames_consumed = 0_u64;
    for frame in out.chunks_mut(out_channels) {
        if queue.len() >= 2 {
            let left = queue.pop_front().unwrap_or(0.0) * gain;
            let right = queue.pop_front().unwrap_or(0.0) * gain;
            if out_channels == 1 {
                frame[0] = (left + right) * 0.5;
            } else {
                frame[0] = left;
                frame[1] = right;
                for extra in frame.iter_mut().skip(2) {
                    *extra = 0.0;
                }
            }
            frames_consumed += 1;
        } else {
            frame.fill(0.0);
        }
    }
    if frames_consumed > 0 {
        state
            .consumed_frames
            .fetch_add(frames_consumed, Ordering::Relaxed);
    }
}
