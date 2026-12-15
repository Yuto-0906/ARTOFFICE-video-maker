pub mod audio;
pub mod decoder;
pub mod frame_buffer;

use std::{
    path::PathBuf,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

use aov_core::{models::MediaInfo, tools};
use tokio::{io::AsyncReadExt, runtime::Handle, task::JoinHandle};

use crate::{
    audio::AudioOutput,
    decoder::{
        compute_preview_dimensions, extract_frame, read_exact_or_eof, spawn_audio_stream,
        spawn_video_stream,
    },
    frame_buffer::{DecodedFrame, FrameRingBuffer},
};

pub use frame_buffer::DecodedFrame as PlayerFrame;

#[derive(Debug, Clone)]
pub struct PlayerSnapshot {
    pub current_seconds: f64,
    pub playing: bool,
    pub loading: bool,
    pub error: Option<String>,
    pub frame: Option<Arc<DecodedFrame>>,
}

struct SourceState {
    path: PathBuf,
    media: MediaInfo,
    start_bound: f64,
    stop_bound: f64,
}

struct SharedState {
    source: Option<SourceState>,
    current_seconds: f64,
    playing: bool,
    loading: bool,
    error: Option<String>,
    frame: Option<Arc<DecodedFrame>>,
    ring: FrameRingBuffer,
    max_width: u32,
    max_height: u32,
}

pub struct VideoPlayer {
    rt: Handle,
    shared: Arc<Mutex<SharedState>>,
    audio: Arc<AudioOutput>,
    generation: Arc<AtomicU64>,
    scrub_generation: Arc<AtomicU64>,
    active_task: Mutex<Option<JoinHandle<()>>>,
    scrub_task: Mutex<Option<JoinHandle<()>>>,
    on_update: Arc<dyn Fn() + Send + Sync>,
}

impl Drop for VideoPlayer {
    fn drop(&mut self) {
        self.stop_tasks();
    }
}

impl VideoPlayer {
    pub fn new(rt: Handle, on_update: Arc<dyn Fn() + Send + Sync>) -> Self {
        let audio = Arc::new(AudioOutput::try_open(1.0, false));
        Self {
            rt,
            shared: Arc::new(Mutex::new(SharedState {
                source: None,
                current_seconds: 0.0,
                playing: false,
                loading: false,
                error: None,
                frame: None,
                ring: FrameRingBuffer::default(),
                max_width: 1280,
                max_height: 720,
            })),
            audio,
            generation: Arc::new(AtomicU64::new(0)),
            scrub_generation: Arc::new(AtomicU64::new(0)),
            active_task: Mutex::new(None),
            scrub_task: Mutex::new(None),
            on_update,
        }
    }

    pub fn snapshot(&self) -> PlayerSnapshot {
        let state = self.shared.lock().unwrap();
        PlayerSnapshot {
            current_seconds: state.current_seconds,
            playing: state.playing,
            loading: state.loading,
            error: state.error.clone(),
            frame: state.frame.clone(),
        }
    }

    pub fn set_volume(&self, volume: f32, muted: bool) {
        self.audio.set_volume(volume, muted);
    }

    pub fn set_max_dimensions(&self, width: u32, height: u32) {
        let mut state = self.shared.lock().unwrap();
        state.max_width = width.max(320);
        state.max_height = height.max(180);
    }

    pub fn set_bounds(&self, start_bound: f64, stop_bound: f64) {
        let mut state = self.shared.lock().unwrap();
        if let Some(src) = state.source.as_mut() {
            src.start_bound = start_bound.max(0.0);
            src.stop_bound = stop_bound.max(src.start_bound);
        }
    }

    pub fn load_source(
        &self,
        path: impl Into<PathBuf>,
        media: MediaInfo,
        initial_seconds: f64,
        start_bound: f64,
        stop_bound: f64,
    ) {
        self.stop_tasks();
        let path = path.into();
        let clamped = initial_seconds.clamp(0.0, media.duration_seconds.max(0.0));
        {
            let mut state = self.shared.lock().unwrap();
            let same_path = state.source.as_ref().is_some_and(|s| s.path == path);
            if !same_path {
                state.ring.clear();
                state.frame = None;
            }
            state.source = Some(SourceState {
                path,
                media,
                start_bound: start_bound.max(0.0),
                stop_bound: stop_bound.max(start_bound.max(0.0)),
            });
            state.current_seconds = clamped;
            state.playing = false;
            state.loading = true;
            state.error = None;
        }
        (self.on_update)();
        self.spawn_seek_frame(clamped, false);
    }

    pub fn seek(&self, seconds: f64) {
        let (target, was_playing, out_of_bounds) = {
            let mut state = self.shared.lock().unwrap();
            let Some(src) = state.source.as_ref() else {
                return;
            };
            let clamped = seconds.clamp(0.0, src.media.duration_seconds.max(0.0));
            let oob = clamped < src.start_bound || clamped >= src.stop_bound;
            let keep_playing = state.playing && !oob;
            state.current_seconds = clamped;
            state.playing = keep_playing;
            state.error = None;
            (clamped, keep_playing, oob)
        };
        if out_of_bounds {
            self.audio.set_paused(true);
        }
        self.stop_tasks();
        if was_playing {
            self.start_playback(target);
        } else {
            self.spawn_seek_frame(target, true);
        }
    }

    pub fn scrub(&self, seconds: f64) {
        let target = {
            let mut state = self.shared.lock().unwrap();
            let Some(src) = state.source.as_ref() else {
                return;
            };
            let clamped = seconds.clamp(0.0, src.media.duration_seconds.max(0.0));
            state.current_seconds = clamped;
            if state.playing {
                state.playing = false;
            }
            clamped
        };
        self.stop_active_task();
        self.audio.set_paused(true);

        if let Some(hit) = self.try_ring_hit(target) {
            {
                let mut state = self.shared.lock().unwrap();
                state.frame = Some(hit);
                state.loading = false;
            }
            (self.on_update)();
            return;
        }

        let gen = self.scrub_generation.fetch_add(1, Ordering::SeqCst) + 1;
        if let Some(old) = self.scrub_task.lock().unwrap().take() {
            old.abort();
        }
        let shared = Arc::clone(&self.shared);
        let scrub_gen = Arc::clone(&self.scrub_generation);
        let on_update = Arc::clone(&self.on_update);
        let handle = self.rt.spawn(async move {
            tokio::time::sleep(Duration::from_millis(45)).await;
            if scrub_gen.load(Ordering::SeqCst) != gen {
                return;
            }
            let params = {
                let state = shared.lock().unwrap();
                state.source.as_ref().map(|s| {
                    let (w, h) = compute_preview_dimensions(
                        s.media.width,
                        s.media.height,
                        state.max_width,
                        state.max_height,
                    );
                    (s.path.clone(), w, h)
                })
            };
            let Some((path, width, height)) = params else {
                return;
            };
            let Some(ffmpeg) = tools::ffmpeg() else {
                return;
            };
            if let Ok(frame) = extract_frame(&ffmpeg, &path, target, width, height).await {
                if scrub_gen.load(Ordering::SeqCst) != gen {
                    return;
                }
                let arc_frame = Arc::new(frame);
                {
                    let mut state = shared.lock().unwrap();
                    state.ring.push(Arc::clone(&arc_frame));
                    state.frame = Some(arc_frame);
                    state.loading = false;
                }
                on_update();
            }
        });
        *self.scrub_task.lock().unwrap() = Some(handle);
        (self.on_update)();
    }

    pub fn play(&self) {
        let start_from = {
            let mut state = self.shared.lock().unwrap();
            let Some(src) = state.source.as_ref() else {
                return;
            };
            if state.playing {
                return;
            }
            let pos = if state.current_seconds >= src.stop_bound
                || state.current_seconds < src.start_bound
            {
                src.start_bound
            } else {
                state.current_seconds
            };
            state.current_seconds = pos;
            state.playing = true;
            state.error = None;
            pos
        };
        self.stop_tasks();
        self.start_playback(start_from);
    }

    pub fn pause(&self) {
        {
            let mut state = self.shared.lock().unwrap();
            if !state.playing {
                return;
            }
            state.playing = false;
        }
        self.stop_tasks();
        (self.on_update)();
    }

    pub fn toggle(&self) {
        let is_playing = self.shared.lock().unwrap().playing;
        if is_playing {
            self.pause();
        } else {
            self.play();
        }
    }

    pub fn stop(&self) {
        self.stop_tasks();
        let mut state = self.shared.lock().unwrap();
        state.playing = false;
        state.loading = false;
    }

    fn stop_active_task(&self) {
        self.generation.fetch_add(1, Ordering::SeqCst);
        self.audio.set_paused(true);
        self.audio.reset();
        if let Some(handle) = self.active_task.lock().unwrap().take() {
            handle.abort();
        }
    }

    fn stop_tasks(&self) {
        self.stop_active_task();
        self.scrub_generation.fetch_add(1, Ordering::SeqCst);
        if let Some(handle) = self.scrub_task.lock().unwrap().take() {
            handle.abort();
        }
    }

    fn try_ring_hit(&self, target: f64) -> Option<Arc<DecodedFrame>> {
        let state = self.shared.lock().unwrap();
        let fps = state
            .source
            .as_ref()
            .map(|s| s.media.fps.value())
            .filter(|v| *v > 0.0)
            .unwrap_or(30.0);
        let tolerance = 0.5 / fps;
        state.ring.find_nearest(target, tolerance)
    }

    fn spawn_seek_frame(&self, target: f64, prefer_ring: bool) {
        if prefer_ring {
            if let Some(hit) = self.try_ring_hit(target) {
                {
                    let mut state = self.shared.lock().unwrap();
                    state.frame = Some(hit);
                    state.loading = false;
                    state.error = None;
                }
                (self.on_update)();
                return;
            }
        }

        let gen = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
        {
            let mut state = self.shared.lock().unwrap();
            state.loading = true;
        }
        (self.on_update)();

        let shared = Arc::clone(&self.shared);
        let generation = Arc::clone(&self.generation);
        let on_update = Arc::clone(&self.on_update);

        let handle = self.rt.spawn(async move {
            let params = {
                let state = shared.lock().unwrap();
                state.source.as_ref().map(|s| {
                    let (w, h) = compute_preview_dimensions(
                        s.media.width,
                        s.media.height,
                        state.max_width,
                        state.max_height,
                    );
                    (s.path.clone(), w, h)
                })
            };
            let Some((path, width, height)) = params else {
                return;
            };
            let Some(ffmpeg) = tools::ffmpeg() else {
                let mut state = shared.lock().unwrap();
                state.loading = false;
                state.error = Some("FFmpegが見つかりません。".to_string());
                drop(state);
                on_update();
                return;
            };
            let result = extract_frame(&ffmpeg, &path, target, width, height).await;
            if generation.load(Ordering::SeqCst) != gen {
                return;
            }
            {
                let mut state = shared.lock().unwrap();
                state.loading = false;
                match result {
                    Ok(frame) => {
                        let arc_frame = Arc::new(frame);
                        state.ring.push(Arc::clone(&arc_frame));
                        state.frame = Some(arc_frame);
                        state.error = None;
                    }
                    Err(err) => {
                        state.error = Some(format!("{err:#}"));
                    }
                }
            }
            on_update();
        });
        *self.active_task.lock().unwrap() = Some(handle);
    }

    fn start_playback(&self, start_from: f64) {
        let gen = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
        {
            let mut state = self.shared.lock().unwrap();
            state.loading = true;
            state.playing = true;
        }
        (self.on_update)();

        let shared = Arc::clone(&self.shared);
        let generation = Arc::clone(&self.generation);
        let audio = Arc::clone(&self.audio);
        let on_update = Arc::clone(&self.on_update);

        let handle = self.rt.spawn(async move {
            let params = {
                let state = shared.lock().unwrap();
                state.source.as_ref().map(|s| {
                    let (w, h) = compute_preview_dimensions(
                        s.media.width,
                        s.media.height,
                        state.max_width,
                        state.max_height,
                    );
                    let fps = s.media.fps.value().max(1.0);
                    (s.path.clone(), w, h, fps, s.media.has_audio)
                })
            };
            let Some((path, width, height, fps, has_audio)) = params else {
                return;
            };
            let Some(ffmpeg) = tools::ffmpeg() else {
                let mut state = shared.lock().unwrap();
                state.loading = false;
                state.playing = false;
                state.error = Some("FFmpegが見つかりません。".to_string());
                drop(state);
                on_update();
                return;
            };

            let mut video_child =
                match spawn_video_stream(&ffmpeg, &path, start_from, width, height) {
                    Ok(child) => child,
                    Err(err) => {
                        let mut state = shared.lock().unwrap();
                        state.loading = false;
                        state.playing = false;
                        state.error = Some(format!("{err:#}"));
                        drop(state);
                        on_update();
                        return;
                    }
                };
            let Some(mut video_stdout) = video_child.stdout.take() else {
                return;
            };

            let mut audio_task: Option<JoinHandle<()>> = None;
            let use_audio_clock = has_audio && audio.has_device();
            audio.reset();
            if use_audio_clock {
                let sample_rate = audio.sample_rate();
                if let Ok(mut audio_child) =
                    spawn_audio_stream(&ffmpeg, &path, start_from, sample_rate)
                {
                    if let Some(mut audio_stdout) = audio_child.stdout.take() {
                        let audio_sink = Arc::clone(&audio);
                        let gen_ref = Arc::clone(&generation);
                        audio_task = Some(tokio::spawn(async move {
                            let mut buf = vec![0_u8; 4096 * 4];
                            loop {
                                if gen_ref.load(Ordering::SeqCst) != gen {
                                    let _ = audio_child.kill().await;
                                    break;
                                }
                                if audio_sink.queued_frames() > sample_rate as usize {
                                    tokio::time::sleep(Duration::from_millis(20)).await;
                                    continue;
                                }
                                match audio_stdout.read(&mut buf).await {
                                    Ok(0) | Err(_) => {
                                        let _ = audio_child.kill().await;
                                        break;
                                    }
                                    Ok(n) => {
                                        let aligned = n & !3;
                                        if aligned > 0 {
                                            let mut floats = Vec::with_capacity(aligned / 4);
                                            for chunk in buf[..aligned].chunks_exact(4) {
                                                floats.push(f32::from_le_bytes([
                                                    chunk[0], chunk[1], chunk[2], chunk[3],
                                                ]));
                                            }
                                            audio_sink.push_stereo_f32(&floats);
                                        }
                                    }
                                }
                            }
                            let _ = audio_child.wait().await;
                        }));
                    }
                }
            }

            audio.set_paused(!use_audio_clock);
            let frame_bytes = (width as usize) * (height as usize) * 4;
            let mut frame_index = 0_u64;
            let wall_start = Instant::now();

            loop {
                if generation.load(Ordering::SeqCst) != gen {
                    break;
                }
                let mut raw = vec![0_u8; frame_bytes];
                match read_exact_or_eof(&mut video_stdout, &mut raw).await {
                    Ok(true) => {}
                    Ok(false) => {
                        let mut state = shared.lock().unwrap();
                        state.playing = false;
                        state.loading = false;
                        drop(state);
                        on_update();
                        break;
                    }
                    Err(err) => {
                        let mut state = shared.lock().unwrap();
                        state.playing = false;
                        state.loading = false;
                        state.error = Some(format!("映像再生が中断されました: {err}"));
                        drop(state);
                        on_update();
                        break;
                    }
                }
                if generation.load(Ordering::SeqCst) != gen {
                    break;
                }

                let pts = start_from + (frame_index as f64 / fps);
                frame_index += 1;

                let stop_bound = {
                    let state = shared.lock().unwrap();
                    state
                        .source
                        .as_ref()
                        .map(|s| s.stop_bound)
                        .unwrap_or(f64::INFINITY)
                };

                if pts >= stop_bound {
                    let mut state = shared.lock().unwrap();
                    state.current_seconds = stop_bound;
                    state.playing = false;
                    state.loading = false;
                    drop(state);
                    on_update();
                    break;
                }

                // 音声クロックまたはウォールクロックに合わせて待機
                loop {
                    if generation.load(Ordering::SeqCst) != gen {
                        break;
                    }
                    let clock_seconds = if use_audio_clock {
                        let played = audio.played_seconds();
                        if played > 0.001 {
                            start_from + played
                        } else {
                            start_from + wall_start.elapsed().as_secs_f64()
                        }
                    } else {
                        start_from + wall_start.elapsed().as_secs_f64()
                    };
                    let lead = pts - clock_seconds;
                    if lead <= 0.002 {
                        break;
                    }
                    tokio::time::sleep(Duration::from_secs_f64(lead.min(0.03))).await;
                }

                if generation.load(Ordering::SeqCst) != gen {
                    break;
                }

                let decoded = Arc::new(DecodedFrame {
                    pts_seconds: pts,
                    width,
                    height,
                    rgba: raw,
                });
                {
                    let mut state = shared.lock().unwrap();
                    state.ring.push(Arc::clone(&decoded));
                    state.frame = Some(decoded);
                    state.current_seconds = pts;
                    state.loading = false;
                }
                on_update();
            }

            audio.set_paused(true);
            audio.reset();
            let _ = video_child.kill().await;
            let _ = video_child.wait().await;
            if let Some(task) = audio_task {
                task.abort();
            }
        });

        *self.active_task.lock().unwrap() = Some(handle);
    }
}

#[cfg(test)]
mod tests {
    use std::{
        process::Command as StdCommand,
        sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        },
        time::Duration,
    };

    use aov_core::{media, tools};

    use super::*;

    #[test]
    fn computes_even_preview_dimensions_respecting_aspect_and_bounds() {
        assert_eq!(
            compute_preview_dimensions(3840, 2160, 1280, 720),
            (1280, 720)
        );
        assert_eq!(
            compute_preview_dimensions(1080, 1920, 1280, 720),
            (404, 720)
        );
        assert_eq!(compute_preview_dimensions(96, 64, 1280, 720), (96, 64));
    }

    #[test]
    fn ring_buffer_serves_adjacent_frame_step_without_redecode() {
        let mut ring = FrameRingBuffer::new(4);
        for i in 0..4 {
            ring.push(Arc::new(DecodedFrame {
                pts_seconds: i as f64 / 30.0,
                width: 2,
                height: 2,
                rgba: vec![i as u8; 16],
            }));
        }
        let hit = ring.find_nearest(2.0 / 30.0, 0.5 / 30.0).unwrap();
        assert_eq!(hit.rgba[0], 2);
        assert!(ring.find_nearest(10.0, 0.5 / 30.0).is_none());
    }

    #[tokio::test]
    async fn extracts_rgba_frames_across_mixed_formats() {
        let Some(ffmpeg) = tools::ffmpeg() else {
            return;
        };
        let temp = tempfile::tempdir().unwrap();
        for (ext, vcodec, acodec) in [("mp4", "libx264", "aac"), ("mkv", "libx264", "flac")] {
            let source = temp.path().join(format!("sample.{ext}"));
            let ok = StdCommand::new(&ffmpeg)
                .args([
                    "-hide_banner",
                    "-loglevel",
                    "error",
                    "-y",
                    "-f",
                    "lavfi",
                    "-i",
                    "testsrc2=s=160x90:r=30:d=2",
                    "-f",
                    "lavfi",
                    "-i",
                    "sine=frequency=440:sample_rate=48000:duration=2",
                    "-shortest",
                    "-c:v",
                    vcodec,
                    "-c:a",
                    acodec,
                ])
                .arg(&source)
                .status()
                .unwrap()
                .success();
            assert!(ok, "{ext}");
            let frame = extract_frame(&ffmpeg, &source, 0.8, 160, 90).await.unwrap();
            assert_eq!((frame.width, frame.height), (160, 90));
            assert_eq!(frame.rgba.len(), 160 * 90 * 4);
        }
    }

    #[tokio::test]
    async fn controller_seeks_plays_and_stops_at_out_bound() {
        let Some(ffmpeg) = tools::ffmpeg() else {
            return;
        };
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("play.mp4");
        let ok = StdCommand::new(&ffmpeg)
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=s=160x90:r=30:d=3",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:sample_rate=48000:duration=3",
                "-shortest",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-c:a",
                "aac",
            ])
            .arg(&source)
            .status()
            .unwrap()
            .success();
        assert!(ok);

        let info = media::probe_paths(vec![source.to_string_lossy().into_owned()])
            .await
            .remove(0)
            .media
            .unwrap();
        let updates = Arc::new(AtomicUsize::new(0));
        let updates_cb = Arc::clone(&updates);
        let player = VideoPlayer::new(
            tokio::runtime::Handle::current(),
            Arc::new(move || {
                updates_cb.fetch_add(1, Ordering::Relaxed);
            }),
        );

        player.load_source(&source, info, 0.2, 0.2, 0.7);
        for _ in 0..50 {
            if !player.snapshot().loading && player.snapshot().frame.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let snap = player.snapshot();
        assert!(snap.frame.is_some(), "{:?}", snap.error);
        assert!(!snap.playing);

        player.play();
        let mut stopped_at_bound = false;
        for _ in 0..80 {
            let s = player.snapshot();
            if !s.playing && (s.current_seconds - 0.7).abs() < 0.05 {
                stopped_at_bound = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(
            stopped_at_bound,
            "snapshot={:?}",
            player.snapshot().current_seconds
        );
        assert!(updates.load(Ordering::Relaxed) > 0);
        player.stop();
    }
}
