use std::{
    collections::{HashMap, HashSet},
    ffi::OsString,
    fs, io,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, LazyLock,
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use fontdue::{Font, FontSettings};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, BufReader},
    process::Command,
    sync::{watch, Mutex, Semaphore},
    task::JoinSet,
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::{
    models::{
        ClipV1, OutputPaths, Rational, RenderFinished, RenderProgress, RenderRequest,
        RenderStarted, Resolution,
    },
    process_control, thumbnail, timeline, tools,
};

const TRANSITION_SECONDS: f64 = timeline::TRANSITION_SECONDS;
const FILTER_FONT_FILE: &str = "NotoSansJP-Black.ttf";
const OUTPUT_FPS: &str = "60000/1001";

pub type ProgressCallback = Arc<dyn Fn(RenderProgress) + Send + Sync>;
pub type FinishedCallback = Arc<dyn Fn(RenderFinished) + Send + Sync>;

#[derive(Default)]
struct ProcessBook {
    paused: bool,
    active_pids: HashSet<u32>,
    suspended_pids: HashSet<u32>,
}

struct PauseClock {
    started: Instant,
    paused_at: Option<Instant>,
    accumulated_paused: Duration,
}

impl PauseClock {
    fn new() -> Self {
        Self {
            started: Instant::now(),
            paused_at: None,
            accumulated_paused: Duration::ZERO,
        }
    }

    fn pause(&mut self) {
        if self.paused_at.is_none() {
            self.paused_at = Some(Instant::now());
        }
    }

    fn resume(&mut self) {
        if let Some(at) = self.paused_at.take() {
            self.accumulated_paused += at.elapsed();
        }
    }

    fn elapsed_seconds(&self) -> f64 {
        let ongoing_pause = self
            .paused_at
            .map(|at| at.elapsed())
            .unwrap_or(Duration::ZERO);
        let active = self
            .started
            .elapsed()
            .saturating_sub(self.accumulated_paused + ongoing_pause);
        active.as_secs_f64()
    }
}

struct JobControl {
    job_id: String,
    cancellation: CancellationToken,
    pause_tx: watch::Sender<bool>,
    book: std::sync::Mutex<ProcessBook>,
    clock: std::sync::Mutex<PauseClock>,
    last_progress: std::sync::Mutex<Option<RenderProgress>>,
    on_progress: Option<ProgressCallback>,
}

struct ActivePidGuard {
    control: Option<Arc<JobControl>>,
    pid: u32,
}

impl Drop for ActivePidGuard {
    fn drop(&mut self) {
        if let Some(control) = self.control.take() {
            control.unregister_pid(self.pid);
        }
    }
}

impl JobControl {
    fn new(job_id: String, on_progress: Option<ProgressCallback>) -> Arc<Self> {
        let (pause_tx, _) = watch::channel(false);
        Arc::new(Self {
            job_id,
            cancellation: CancellationToken::new(),
            pause_tx,
            book: std::sync::Mutex::new(ProcessBook::default()),
            clock: std::sync::Mutex::new(PauseClock::new()),
            last_progress: std::sync::Mutex::new(None),
            on_progress,
        })
    }

    fn elapsed_seconds(&self) -> f64 {
        self.clock.lock().unwrap().elapsed_seconds()
    }

    fn record_and_emit_progress(&self, mut payload: RenderProgress) {
        let is_paused = self.book.lock().unwrap().paused;
        if is_paused && payload.phase == "rendering" {
            payload.phase = "paused".to_string();
            payload.message = "書き出しを一時停止しています。".to_string();
        }
        *self.last_progress.lock().unwrap() = Some(payload.clone());
        if let Some(cb) = &self.on_progress {
            cb(payload);
        }
    }

    fn register_pid(self: &Arc<Self>, pid: u32) -> ActivePidGuard {
        let mut book = self.book.lock().unwrap();
        book.active_pids.insert(pid);
        if book.paused && process_control::suspend_process(pid).is_ok() {
            book.suspended_pids.insert(pid);
        }
        ActivePidGuard {
            control: Some(Arc::clone(self)),
            pid,
        }
    }

    fn unregister_pid(&self, pid: u32) {
        let mut book = self.book.lock().unwrap();
        book.active_pids.remove(&pid);
        book.suspended_pids.remove(&pid);
    }

    fn pause(&self) {
        let mut book = self.book.lock().unwrap();
        if book.paused {
            return;
        }
        book.paused = true;
        let to_suspend: Vec<u32> = book
            .active_pids
            .iter()
            .copied()
            .filter(|pid| !book.suspended_pids.contains(pid))
            .collect();
        for pid in to_suspend {
            if process_control::suspend_process(pid).is_ok() {
                book.suspended_pids.insert(pid);
            }
        }
        drop(book);

        self.clock.lock().unwrap().pause();
        let _ = self.pause_tx.send(true);
        let elapsed = self.elapsed_seconds();
        let snapshot = self.last_progress.lock().unwrap().clone();
        let payload = match snapshot {
            Some(mut prev) => {
                if prev.phase != "finalizing" {
                    prev.phase = "paused".to_string();
                    prev.message = "書き出しを一時停止しています。".to_string();
                    prev.elapsed_seconds = elapsed;
                }
                prev
            }
            None => RenderProgress {
                job_id: self.job_id.clone(),
                phase: "paused".to_string(),
                progress: 0.0,
                elapsed_seconds: elapsed,
                eta_seconds: None,
                encoder: None,
                message: "書き出しを一時停止しています。".to_string(),
            },
        };
        if let Some(cb) = &self.on_progress {
            cb(payload);
        }
    }

    fn resume(&self) {
        let mut book = self.book.lock().unwrap();
        if !book.paused {
            return;
        }
        book.paused = false;
        let to_resume: Vec<u32> = book.suspended_pids.drain().collect();
        drop(book);
        for pid in to_resume {
            let _ = process_control::resume_process(pid);
        }

        self.clock.lock().unwrap().resume();
        let _ = self.pause_tx.send(false);
        let elapsed = self.elapsed_seconds();
        if let Some(mut prev) = self.last_progress.lock().unwrap().clone() {
            if prev.phase == "paused" {
                prev.phase = "rendering".to_string();
                prev.message = "完成動画を書き出しています。".to_string();
                prev.elapsed_seconds = elapsed;
                if let Some(cb) = &self.on_progress {
                    cb(prev);
                }
            }
        }
    }

    fn cancel(&self) {
        let mut book = self.book.lock().unwrap();
        book.paused = false;
        let to_resume: Vec<u32> = book.suspended_pids.drain().collect();
        drop(book);
        for pid in to_resume {
            let _ = process_control::resume_process(pid);
        }
        let _ = self.pause_tx.send(false);
        self.cancellation.cancel();
    }

    async fn wait_if_paused(&self) -> bool {
        let mut rx = self.pause_tx.subscribe();
        while *rx.borrow() {
            tokio::select! {
                biased;
                _ = self.cancellation.cancelled() => return false,
                changed = rx.changed() => {
                    if changed.is_err() {
                        break;
                    }
                }
            }
        }
        !self.cancellation.is_cancelled()
    }
}

#[derive(Clone, Default)]
pub struct RenderState {
    jobs: Arc<Mutex<HashMap<String, Arc<JobControl>>>>,
}

impl RenderState {
    pub async fn pause(&self, job_id: &str) -> bool {
        let control = self.jobs.lock().await.get(job_id).cloned();
        if let Some(control) = control {
            control.pause();
            true
        } else {
            false
        }
    }

    pub async fn resume(&self, job_id: &str) -> bool {
        let control = self.jobs.lock().await.get(job_id).cloned();
        if let Some(control) = control {
            control.resume();
            true
        } else {
            false
        }
    }

    pub async fn cancel(&self, job_id: &str) -> bool {
        let control = self.jobs.lock().await.get(job_id).cloned();
        if let Some(control) = control {
            control.cancel();
            true
        } else {
            false
        }
    }
}

#[derive(Debug, Clone)]
struct EncoderConfig {
    codec: &'static str,
    label: &'static str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GpuPipelineKind {
    Qsv,
    Cuda,
    Amf,
}

#[derive(Debug, Clone)]
struct EncoderCapabilities {
    encoder: EncoderConfig,
    gpu_pipeline: Option<GpuPipelineKind>,
}

static CAPABILITY_CACHE: LazyLock<Mutex<HashMap<PathBuf, EncoderCapabilities>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

enum RunOutcome {
    Completed { encoder: String, paths: OutputPaths },
    Cancelled { encoder: Option<String> },
}

struct RenderArtifactsGuard {
    partials: Vec<PathBuf>,
    working_directory: PathBuf,
}

impl Drop for RenderArtifactsGuard {
    fn drop(&mut self) {
        for partial in &self.partials {
            let _ = fs::remove_file(partial);
        }
        let _ = fs::remove_dir_all(&self.working_directory);
    }
}

struct SleepGuard {
    #[cfg(target_os = "macos")]
    child: Option<std::process::Child>,
}

impl SleepGuard {
    fn acquire() -> Self {
        #[cfg(windows)]
        unsafe {
            use windows_sys::Win32::System::Power::{
                SetThreadExecutionState, ES_CONTINUOUS, ES_SYSTEM_REQUIRED,
            };
            SetThreadExecutionState(ES_CONTINUOUS | ES_SYSTEM_REQUIRED);
        }
        Self {
            #[cfg(target_os = "macos")]
            child: std::process::Command::new("/usr/bin/caffeinate")
                .args(["-i", "-w", &std::process::id().to_string()])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .ok(),
        }
    }
}

impl Drop for SleepGuard {
    fn drop(&mut self) {
        #[cfg(target_os = "macos")]
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        #[cfg(windows)]
        unsafe {
            use windows_sys::Win32::System::Power::{SetThreadExecutionState, ES_CONTINUOUS};
            SetThreadExecutionState(ES_CONTINUOUS);
        }
    }
}

fn safe_stem(value: &str) -> String {
    let mut result = value
        .trim()
        .chars()
        .map(|character| {
            if matches!(
                character,
                '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*'
            ) || character.is_control()
            {
                '_'
            } else {
                character
            }
        })
        .collect::<String>();
    while result.ends_with(['.', ' ']) {
        result.pop();
    }
    if result.is_empty() {
        result = "ライブ動画".to_string();
    }
    let upper = result.to_ascii_uppercase();
    if matches!(
        upper.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    ) {
        result.insert(0, '_');
    }
    result
}

pub fn output_paths_for(request: &RenderRequest) -> Result<OutputPaths> {
    let directory = Path::new(&request.output_directory);
    anyhow::ensure!(directory.is_dir(), "保存先フォルダーが見つかりません。");
    let stem = safe_stem(&request.event_name);
    let video = directory.join(format!("{stem}.mp4"));
    let chapters = directory.join(format!("{stem}_チャプター.txt"));
    let thumbnail = request.thumbnail.as_ref().map(|thumbnail| {
        directory.join(format!(
            "{stem}_サムネイル.{}",
            thumbnail.output_format.extension()
        ))
    });
    let mut existing = Vec::new();
    for path in [&video, &chapters] {
        if path.exists() {
            existing.push(path.to_string_lossy().into_owned());
        }
    }
    if let Some(path) = &thumbnail {
        if path.exists() {
            existing.push(path.to_string_lossy().into_owned());
        }
    }
    Ok(OutputPaths {
        video: video.to_string_lossy().into_owned(),
        chapters: chapters.to_string_lossy().into_owned(),
        thumbnail: thumbnail.map(|path| path.to_string_lossy().into_owned()),
        existing,
    })
}

fn total_duration(clips: &[ClipV1]) -> f64 {
    let source: f64 = clips.iter().map(ClipV1::duration_seconds).sum();
    let transitions = clips
        .iter()
        .skip(1)
        .filter(|clip| !clip.join_with_previous)
        .count();
    (source - TRANSITION_SECONDS * transitions as f64).max(0.0)
}

fn validate_request(request: &RenderRequest) -> Result<OutputPaths> {
    anyhow::ensure!(
        !request.event_name.trim().is_empty(),
        "イベント名を入力してください。"
    );
    anyhow::ensure!(
        !request.clips.is_empty(),
        "動画を1本以上読み込んでください。"
    );
    anyhow::ensure!(
        !request.clips[0].join_with_previous,
        "先頭の動画を前の動画へ連結することはできません。"
    );
    anyhow::ensure!(tools::ffmpeg().is_some(), "FFmpegが見つかりません。");
    anyhow::ensure!(
        tools::font().is_some(),
        "Noto Sans JP Blackが見つかりません。"
    );
    for clip in &request.clips {
        anyhow::ensure!(
            Path::new(&clip.source_path).is_file(),
            "元動画が見つかりません: {}",
            clip.source_path
        );
        anyhow::ensure!(
            clip.media.has_audio,
            "音声のない動画は書き出せません: {}",
            clip.source_file_name
        );
        anyhow::ensure!(
            clip.media.fps.value() > 0.0,
            "フレームレートが不正です: {}",
            clip.source_file_name
        );
        anyhow::ensure!(
            clip.out_frame_exclusive > clip.in_frame,
            "トリミング範囲が不正です: {}",
            clip.band_name
        );
        anyhow::ensure!(!clip.band_name.trim().is_empty(), "バンド名が空です。");
        anyhow::ensure!(
            clip.duration_seconds() > TRANSITION_SECONDS,
            "動画が短すぎます: {}",
            clip.band_name
        );
    }
    let (width, height) = request.dimensions();
    anyhow::ensure!(
        width > 0
            && height > 0
            && width <= 8192
            && height <= 8192
            && width % 2 == 0
            && height % 2 == 0,
        "出力の幅と高さには8192以下の正の偶数が必要です。"
    );
    let fps = request.fps();
    anyhow::ensure!(
        fps.numerator > 0
            && fps.denominator > 0
            && fps.value() <= 480.0
            && fps.numerator <= i32::MAX as u64,
        "出力フレームレートが不正です。"
    );
    let paths = output_paths_for(request)?;
    anyhow::ensure!(
        request.overwrite || paths.existing.is_empty(),
        "出力先に同名ファイルがあります。"
    );
    let estimated =
        ((request.bitrate() + 384_000) as f64 * total_duration(&request.clips) / 8.0 * 1.1) as u64;
    let free = fs2::available_space(&request.output_directory)
        .context("保存先の空き容量を確認できませんでした。")?;
    anyhow::ensure!(
        free >= estimated,
        "保存先の空き容量が不足しています。必要容量の目安は{:.1}GBです。",
        estimated as f64 / 1_073_741_824.0
    );
    Ok(paths)
}

fn partial_path(path: &Path) -> PathBuf {
    let stem = path.file_stem().unwrap_or_default().to_string_lossy();
    let extension = path.extension().unwrap_or_default().to_string_lossy();
    path.with_file_name(format!("{stem}.partial.{extension}"))
}

fn working_directory(job_id: &str) -> Result<PathBuf> {
    let directory = dirs::cache_dir()
        .context("キャッシュフォルダーが見つかりません。")?
        .join("ARTOFFICE-video-maker")
        .join(format!("render-{job_id}"));
    fs::create_dir_all(&directory).context("書き出し用キャッシュを作成できませんでした。")?;
    Ok(directory)
}

fn measured_font_size(font_path: &Path, text: &str, base: f32, max_width: f32) -> f32 {
    let Ok(bytes) = fs::read(font_path) else {
        return base;
    };
    let Ok(font) = Font::from_bytes(bytes, FontSettings::default()) else {
        return base;
    };
    let mut size = base;
    while size > base * 0.5 {
        let width: f32 = text
            .chars()
            .map(|character| font.metrics(character, size).advance_width)
            .sum();
        if width <= max_width {
            return size;
        }
        size -= 2.0;
    }
    size
}

#[derive(Debug, Clone, Copy)]
struct InputSeek {
    pre_ss: Option<f64>,
    pre_t: Option<f64>,
    filter_start: f64,
    filter_end: f64,
}

#[derive(Debug, Clone)]
struct GraphClipSpec {
    clip: ClipV1,
    show_title: bool,
    input_seek: InputSeek,
}

#[derive(Debug, Clone)]
struct GpuDirectSpec {
    clip: ClipV1,
    input_seek: InputSeek,
}

#[derive(Debug, Clone)]
enum SegmentJob {
    FilterGraph(Vec<GraphClipSpec>),
    GpuDirect(Box<GpuDirectSpec>),
}

fn compute_input_seek(clip: &ClipV1, enable_input_seek: bool) -> InputSeek {
    let start = clip.start_seconds();
    let end = clip.end_seconds();
    let duration = clip.duration_seconds();
    if !enable_input_seek {
        return InputSeek {
            pre_ss: None,
            pre_t: None,
            filter_start: start,
            filter_end: end,
        };
    }
    let ext = Path::new(&clip.source_path)
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    let safe_seek_container = matches!(ext.as_str(), "mp4" | "mov" | "mkv" | "webm");
    if safe_seek_container && start > 2.0 {
        let preroll = 3.0_f64.min(start);
        InputSeek {
            pre_ss: Some(start - preroll),
            pre_t: Some(duration + preroll + 1.0),
            filter_start: preroll,
            filter_end: preroll + duration,
        }
    } else {
        let pre_t = if clip.media.duration_seconds > end + 2.0 {
            Some(end + 1.0)
        } else {
            None
        };
        InputSeek {
            pre_ss: None,
            pre_t,
            filter_start: start,
            filter_end: end,
        }
    }
}

fn needs_deinterlace(clip: &ClipV1) -> bool {
    clip.media
        .field_order
        .as_deref()
        .is_some_and(|order| order != "progressive" && order != "unknown")
}

fn needs_scale(clip: &ClipV1, target_dimensions: (u32, u32)) -> bool {
    (clip.media.width, clip.media.height) != target_dimensions
        || clip.media.rotation_degrees.abs() > 0.01
}

fn supports_gpu_decode(video_codec: &str) -> bool {
    matches!(video_codec, "h264" | "hevc" | "vp9" | "av1")
}

struct FilterGraphParams<'a> {
    specs: &'a [GraphClipSpec],
    resolution: Resolution,
    dimensions: (u32, u32),
    font_path: &'a Path,
    working: &'a Path,
    fps: &'a str,
    graph_file_name: &'a str,
    title_prefix: &'a str,
}

fn build_filter_graph_specs(params: FilterGraphParams<'_>) -> Result<PathBuf> {
    let FilterGraphParams {
        specs,
        resolution,
        dimensions,
        font_path,
        working,
        fps,
        graph_file_name,
        title_prefix,
    } = params;
    let (width, height) = dimensions;
    let working_font = working.join(FILTER_FONT_FILE);
    if !working_font.exists() {
        fs::copy(font_path, &working_font).context("書き出し用フォントを準備できませんでした。")?;
    }
    let escaped_font = FILTER_FONT_FILE;
    let base_font_size = if dimensions == resolution.dimensions() {
        resolution.font_size()
    } else {
        height as f32 / 15.0
    };
    let mut graph = String::new();
    for (index, spec) in specs.iter().enumerate() {
        let clip = &spec.clip;
        let seek = &spec.input_seek;
        graph.push_str(&format!(
            "[{index}:v]trim=start={:.9}:end={:.9},setpts=PTS-STARTPTS",
            seek.filter_start, seek.filter_end,
        ));
        if needs_deinterlace(clip) {
            graph.push_str(",yadif=deint=interlaced");
        }
        graph.push_str(&format!(",fps={fps}"));
        if needs_scale(clip, dimensions) {
            graph.push_str(&format!(
                ",scale={width}:{height}:force_original_aspect_ratio=decrease:flags=lanczos,pad={width}:{height}:(ow-iw)/2:(oh-ih)/2:color=black"
            ));
        }
        graph.push_str(",setsar=1,format=yuv420p,settb=AVTB");
        if spec.show_title {
            let escaped_title = format!("{title_prefix}-{index}.txt");
            let title_path = working.join(&escaped_title);
            fs::write(&title_path, clip.band_name.as_bytes())
                .context("バンド名の一時ファイルを作成できませんでした。")?;
            let font_size = measured_font_size(
                font_path,
                &clip.band_name,
                base_font_size,
                width as f32 * 0.85,
            );
            graph.push_str(&format!(
                ",drawtext=fontfile='{escaped_font}':textfile='{escaped_title}':fontcolor=white:fontsize={font_size:.2}:x=w*0.05:y=h-text_h-h*0.05:alpha='if(lt(t,0.5),t/0.5,if(lt(t,4.5),1,if(lt(t,5),(5-t)/0.5,0)))':enable='between(t,0,5)'"
            ));
        }
        graph.push_str(&format!("[v{index}];\n"));
        graph.push_str(&format!(
            "[{index}:a]atrim=start={:.9}:end={:.9},asetpts=PTS-STARTPTS,aresample=48000:async=0:first_pts=0,aformat=sample_fmts=fltp:sample_rates=48000:channel_layouts=stereo[a{index}];\n",
            seek.filter_start, seek.filter_end,
        ));
    }

    let (video_output, audio_output) = if specs.len() == 1 {
        ("v0".to_string(), "a0".to_string())
    } else {
        let mut accumulated =
            (specs[0].input_seek.filter_end - specs[0].input_seek.filter_start).max(0.0);
        let mut previous_video = "v0".to_string();
        let mut previous_audio = "a0".to_string();
        for (index, spec) in specs.iter().enumerate().skip(1) {
            let clip_len = (spec.input_seek.filter_end - spec.input_seek.filter_start).max(0.0);
            let output_video = format!("vx{index}");
            let output_audio = format!("ax{index}");
            if spec.clip.join_with_previous {
                graph.push_str(&format!(
                    "[{previous_video}][v{index}]concat=n=2:v=1:a=0[{output_video}];\n"
                ));
                graph.push_str(&format!(
                    "[{previous_audio}][a{index}]concat=n=2:v=0:a=1[{output_audio}];\n"
                ));
                accumulated += clip_len;
            } else {
                let offset = (accumulated - TRANSITION_SECONDS).max(0.0);
                graph.push_str(&format!(
                    "[{previous_video}][v{index}]xfade=transition=fade:duration={TRANSITION_SECONDS}:offset={offset:.9}[{output_video}];\n"
                ));
                graph.push_str(&format!(
                    "[{previous_audio}][a{index}]acrossfade=d={TRANSITION_SECONDS}:c1=tri:c2=tri[{output_audio}];\n"
                ));
                accumulated += clip_len - TRANSITION_SECONDS;
            }
            previous_video = output_video;
            previous_audio = output_audio;
        }
        (previous_video, previous_audio)
    };
    graph.push_str(&format!(
        "[{video_output}]setparams=range=tv:color_primaries=bt709:color_trc=bt709:colorspace=bt709[vout];\n[{audio_output}]anull[aout]\n"
    ));
    let graph_path = working.join(graph_file_name);
    fs::write(&graph_path, graph.as_bytes()).context("FFmpegフィルターを作成できませんでした。")?;
    Ok(graph_path)
}

#[cfg(test)]
fn build_filter_graph(
    clips: &[ClipV1],
    resolution: Resolution,
    dimensions: (u32, u32),
    font_path: &Path,
    working: &Path,
) -> Result<PathBuf> {
    build_filter_graph_with_rate(
        clips, resolution, dimensions, font_path, working, true, OUTPUT_FPS,
    )
}

#[cfg(test)]
fn build_filter_graph_with_rate(
    clips: &[ClipV1],
    resolution: Resolution,
    dimensions: (u32, u32),
    font_path: &Path,
    working: &Path,
    show_first_title: bool,
    fps: &str,
) -> Result<PathBuf> {
    let specs: Vec<GraphClipSpec> = clips
        .iter()
        .enumerate()
        .map(|(index, clip)| {
            let starts_band = index == 0 || !clip.join_with_previous;
            GraphClipSpec {
                clip: clip.clone(),
                show_title: starts_band && (index > 0 || show_first_title),
                input_seek: compute_input_seek(clip, false),
            }
        })
        .collect();
    build_filter_graph_specs(FilterGraphParams {
        specs: &specs,
        resolution,
        dimensions,
        font_path,
        working,
        fps,
        graph_file_name: "filter-graph.txt",
        title_prefix: "title",
    })
}

fn encoder_args(
    config: &EncoderConfig,
    resolution: Resolution,
    bitrate_override: Option<u64>,
) -> Vec<OsString> {
    encoder_args_with_rate(
        config,
        bitrate_override.unwrap_or_else(|| resolution.bitrate()),
        crate::models::FrameRate::default().resolve(None),
        true,
    )
}

fn encoder_args_with_rate(
    config: &EncoderConfig,
    bitrate: u64,
    fps: Rational,
    allow_bframes: bool,
) -> Vec<OsString> {
    let maxrate = bitrate * 7 / 5;
    let bufsize = bitrate * 2;
    let mut args = Vec::<OsString>::new();
    macro_rules! push {
        ($value:expr) => {
            args.push(OsString::from($value))
        };
    }
    match config.codec {
        "h264_nvenc" => {
            push!("-preset");
            push!("p4");
            push!("-tune");
            push!("hq");
            push!("-rc");
            push!("vbr");
            push!("-spatial-aq");
            push!("1");
        }
        "h264_qsv" => {
            push!("-preset");
            push!("medium");
            push!("-async_depth");
            push!("8");
        }
        "h264_amf" => {
            push!("-quality");
            push!("balanced");
            push!("-rc");
            push!("vbr_peak");
        }
        "libx264" => {
            push!("-preset");
            push!("medium");
            push!("-sc_threshold");
            push!("0");
        }
        "h264_videotoolbox" => {
            push!("-allow_sw");
            push!("0");
            push!("-fps_mode:v");
            push!("cfr");
            // VideoToolbox can omit packet durations, leaving MP4's final frame
            // one track tick long. Keep every packet at the fixed output duration
            // without changing PTS/DTS or the ordering of B-frames.
            push!("-bsf:v");
            push!(format!(
                "setts=time_base=1/{}:prescale=1:pts=PTS:dts=DTS:duration={}",
                fps.numerator, fps.denominator
            ));
            push!("-video_track_timescale");
            push!(fps.numerator.to_string());
        }
        _ => {}
    }
    push!("-b:v");
    push!(bitrate.to_string());
    if config.codec != "h264_mf" {
        push!("-maxrate");
        push!(maxrate.to_string());
        push!("-bufsize");
        push!(bufsize.to_string());
        push!("-profile:v");
        push!("high");
        push!("-bf");
        push!(if !allow_bframes && config.codec == "h264_videotoolbox" {
            "0"
        } else {
            "2"
        });
    } else {
        // h264_mf accepts the numeric FFmpeg profile identifier, but not the
        // human-readable "high" value accepted by the other encoders.
        push!("-profile:v");
        push!("100");
    }
    push!("-g");
    push!("30");
    args
}

async fn encoder_available(ffmpeg: &Path, config: &EncoderConfig) -> bool {
    let mut command = Command::new(ffmpeg);
    tools::hide_console(&mut command);
    command
        .kill_on_drop(true)
        .arg("-hide_banner")
        .arg("-loglevel")
        .arg("error")
        .arg("-f")
        .arg("lavfi")
        .arg("-i")
        .arg("color=c=black:s=640x360:r=60000/1001:d=0.2")
        .arg("-frames:v")
        .arg("6")
        .arg("-pix_fmt")
        .arg("yuv420p")
        .arg("-c:v")
        .arg(config.codec);
    command.args(encoder_args(config, Resolution::P1080, Some(2_000_000)));
    command.arg("-f").arg("null").arg("-");
    command
        .output()
        .await
        .is_ok_and(|output| output.status.success())
}

#[cfg_attr(target_os = "macos", allow(dead_code))]
async fn gpu_pipeline_available(ffmpeg: &Path, kind: GpuPipelineKind, codec: &str) -> bool {
    let temp = std::env::temp_dir().join(format!("aov-gpuprobe-{}.mp4", Uuid::new_v4()));
    let mut make = Command::new(ffmpeg);
    tools::hide_console(&mut make);
    let created = make
        .kill_on_drop(true)
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "color=c=black:s=320x180:r=60000/1001:d=0.2",
            "-frames:v",
            "6",
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-pix_fmt",
            "yuv420p",
        ])
        .arg(&temp)
        .output()
        .await
        .is_ok_and(|out| out.status.success());
    if !created {
        let _ = fs::remove_file(&temp);
        return false;
    }

    let mut test = Command::new(ffmpeg);
    tools::hide_console(&mut test);
    let (hw_args, vf) = match kind {
        GpuPipelineKind::Qsv => (
            ["-hwaccel", "qsv", "-hwaccel_output_format", "qsv"],
            "vpp_qsv=framerate=60000/1001:format=nv12,settb=AVTB",
        ),
        GpuPipelineKind::Cuda => (
            ["-hwaccel", "cuda", "-hwaccel_output_format", "cuda"],
            "scale_cuda=format=nv12,settb=AVTB",
        ),
        GpuPipelineKind::Amf => (
            ["-hwaccel", "d3d11va", "-hwaccel_output_format", "d3d11"],
            "vpp_amf=format=nv12,settb=AVTB",
        ),
    };
    let ok = test
        .kill_on_drop(true)
        .args(["-hide_banner", "-loglevel", "error"])
        .args(hw_args)
        .arg("-i")
        .arg(&temp)
        .args([
            "-vf", vf, "-c:v", codec, "-b:v", "2000000", "-f", "null", "-",
        ])
        .output()
        .await
        .is_ok_and(|out| out.status.success());
    let _ = fs::remove_file(&temp);
    ok
}

async fn detect_capabilities(
    ffmpeg: &Path,
    cancellation: &CancellationToken,
) -> Result<EncoderCapabilities> {
    if let Some(cached) = CAPABILITY_CACHE.lock().await.get(ffmpeg).cloned() {
        return Ok(cached);
    }

    #[cfg(target_os = "macos")]
    let candidates: Vec<EncoderConfig> = vec![
        EncoderConfig {
            codec: "h264_videotoolbox",
            label: "Apple VideoToolbox",
        },
        EncoderConfig {
            codec: "libx264",
            label: "CPU（libx264）",
        },
    ];
    #[cfg(not(target_os = "macos"))]
    let candidates: Vec<EncoderConfig> = vec![
        EncoderConfig {
            codec: "h264_nvenc",
            label: "NVIDIA NVENC",
        },
        EncoderConfig {
            codec: "h264_qsv",
            label: "Intel Quick Sync",
        },
        EncoderConfig {
            codec: "h264_amf",
            label: "AMD AMF",
        },
        EncoderConfig {
            codec: "h264_mf",
            label: "Windows Media Foundation",
        },
        EncoderConfig {
            codec: "libx264",
            label: "CPU（libx264）",
        },
    ];

    let mut join_set = JoinSet::new();
    for (index, candidate) in candidates.iter().cloned().enumerate() {
        let ffmpeg_path = ffmpeg.to_path_buf();
        join_set.spawn(async move { (index, encoder_available(&ffmpeg_path, &candidate).await) });
    }
    let mut available = vec![false; candidates.len()];
    while let Some(joined) = tokio::select! {
        biased;
        _ = cancellation.cancelled() => {
            join_set.abort_all();
            anyhow::bail!("cancelled");
        }
        res = join_set.join_next() => res,
    } {
        if let Ok((index, ok)) = joined {
            available[index] = ok;
        }
    }

    let selected = candidates
        .into_iter()
        .zip(available)
        .find_map(|(config, ok)| ok.then_some(config))
        .context("利用可能なH.264エンコーダーがありません。")?;

    let gpu_kind = match selected.codec {
        "h264_nvenc" => Some(GpuPipelineKind::Cuda),
        "h264_qsv" => Some(GpuPipelineKind::Qsv),
        "h264_amf" => Some(GpuPipelineKind::Amf),
        _ => None,
    };

    let gpu_pipeline = if let Some(kind) = gpu_kind {
        if cancellation.is_cancelled() {
            anyhow::bail!("cancelled");
        }
        if gpu_pipeline_available(ffmpeg, kind, selected.codec).await {
            Some(kind)
        } else {
            None
        }
    } else {
        None
    };

    let caps = EncoderCapabilities {
        encoder: selected,
        gpu_pipeline,
    };
    CAPABILITY_CACHE
        .lock()
        .await
        .insert(ffmpeg.to_path_buf(), caps.clone());
    Ok(caps)
}

#[cfg(test)]
async fn choose_encoder(ffmpeg: &Path, cancellation: &CancellationToken) -> Result<EncoderConfig> {
    Ok(detect_capabilities(ffmpeg, cancellation).await?.encoder)
}

fn chapter_text(clips: &[ClipV1]) -> String {
    let mut cursor = 0.0_f64;
    let mut rows = Vec::with_capacity(clips.len());
    for (index, clip) in clips.iter().enumerate() {
        if index == 0 || !clip.join_with_previous {
            let seconds = cursor.floor().max(0.0) as u64;
            let hours = seconds / 3600;
            let minutes = (seconds % 3600) / 60;
            let remainder = seconds % 60;
            rows.push(format!(
                "{hours}:{minutes:02}:{remainder:02} {}",
                clip.band_name
            ));
        }
        cursor += clip.duration_seconds();
        if index + 1 < clips.len() && !clips[index + 1].join_with_previous {
            cursor -= TRANSITION_SECONDS;
        }
    }
    format!("{}\r\n", rows.join("\r\n"))
}

struct FfmpegSpecExecution<'a> {
    control: &'a Arc<JobControl>,
    request: &'a RenderRequest,
    encoder: &'a EncoderConfig,
    ffmpeg: &'a Path,
    specs: &'a [GraphClipSpec],
    graph: &'a Path,
    output: &'a Path,
    pcm_audio: bool,
    progress_offset: f64,
    progress_span: f64,
    shared_rendered_us: Option<&'a Arc<AtomicU64>>,
    total_target_seconds: f64,
}

async fn run_monitored_ffmpeg(
    control: &Arc<JobControl>,
    mut command: Command,
    encoder_label: &str,
    progress_offset: f64,
    progress_span: f64,
    shared_rendered_us: Option<&Arc<AtomicU64>>,
    total_target_seconds: f64,
) -> Result<bool> {
    if !control.wait_if_paused().await {
        return Ok(false);
    }
    command
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);

    let mut child = command.spawn().context("FFmpegを起動できませんでした。")?;
    let _pid_guard = child.id().map(|pid| control.register_pid(pid));

    let stdout = child
        .stdout
        .take()
        .context("FFmpegの進捗を取得できませんでした。")?;
    let stderr = child
        .stderr
        .take()
        .context("FFmpegのエラー出力を取得できませんでした。")?;
    let stderr_task = tokio::spawn(async move {
        let mut bytes = Vec::new();
        let mut reader = BufReader::new(stderr);
        let _ = reader.read_to_end(&mut bytes).await;
        String::from_utf8_lossy(&bytes).into_owned()
    });
    let mut last_reported_us = 0_u64;
    let mut lines = BufReader::new(stdout).lines();
    loop {
        tokio::select! {
            _ = control.cancellation.cancelled() => {
                let _ = child.kill().await;
                let _ = child.wait().await;
                let _ = stderr_task.await;
                return Ok(false);
            }
            line = lines.next_line() => {
                match line.context("FFmpegの進捗を読み取れませんでした。")? {
                    Some(line) => {
                        if let Some(value) = line.strip_prefix("out_time_us=").and_then(|value| value.parse::<u64>().ok()) {
                            let effective_us = if let Some(shared) = shared_rendered_us {
                                let delta = value.saturating_sub(last_reported_us);
                                last_reported_us = value;
                                shared.fetch_add(delta, Ordering::Relaxed) + delta
                            } else {
                                value
                            };
                            let rendered_seconds = effective_us as f64 / 1_000_000.0;
                            let ratio = if total_target_seconds > 0.0 {
                                (rendered_seconds / total_target_seconds).clamp(0.0, 1.0)
                            } else {
                                0.0
                            };
                            let progress = (progress_offset + ratio * progress_span).clamp(0.0, 0.999);
                            let elapsed = control.elapsed_seconds();
                            let eta = if progress > 0.005 {
                                Some(((1.0 - progress).max(0.0) * elapsed / progress).max(0.0))
                            } else {
                                None
                            };
                            control.record_and_emit_progress(RenderProgress {
                                job_id: control.job_id.clone(),
                                phase: "rendering".to_string(),
                                progress,
                                elapsed_seconds: elapsed,
                                eta_seconds: eta,
                                encoder: Some(encoder_label.to_string()),
                                message: "完成動画を書き出しています。".to_string(),
                            });
                        }
                    }
                    None => break,
                }
            }
        }
    }
    let status = child
        .wait()
        .await
        .context("FFmpegの終了状態を取得できませんでした。")?;
    let stderr_text = stderr_task
        .await
        .unwrap_or_else(|_| "FFmpegのエラーを取得できませんでした。".to_string());
    if control.cancellation.is_cancelled() {
        return Ok(false);
    }
    anyhow::ensure!(
        status.success(),
        "FFmpegの書き出しに失敗しました。\n{}",
        stderr_text.trim()
    );
    Ok(true)
}

async fn execute_ffmpeg_specs(execution: FfmpegSpecExecution<'_>) -> Result<bool> {
    let FfmpegSpecExecution {
        control,
        request,
        encoder,
        ffmpeg,
        specs,
        graph,
        output,
        pcm_audio,
        progress_offset,
        progress_span,
        shared_rendered_us,
        total_target_seconds,
    } = execution;

    let mut command = Command::new(ffmpeg);
    tools::hide_console(&mut command);
    if let Some(working) = graph.parent() {
        command.current_dir(working);
    }
    command
        .arg("-hide_banner")
        .arg("-loglevel")
        .arg("warning")
        .arg("-y");
    for spec in specs {
        if let Some(ss) = spec.input_seek.pre_ss {
            command.arg("-ss").arg(format!("{ss:.9}"));
        }
        if let Some(t) = spec.input_seek.pre_t {
            command.arg("-t").arg(format!("{t:.9}"));
        }
        command.arg("-i").arg(&spec.clip.source_path);
    }
    let fps = request.fps();
    command
        .arg("-filter_complex_script")
        .arg(graph)
        .arg("-map")
        .arg("[vout]")
        .arg("-map")
        .arg("[aout]")
        .arg("-c:v")
        .arg(encoder.codec)
        .args(encoder_args_with_rate(
            encoder,
            request.bitrate(),
            fps,
            !pcm_audio,
        ))
        .arg("-r")
        .arg(format!("{}/{}", fps.numerator, fps.denominator))
        .arg("-pix_fmt")
        .arg("yuv420p")
        .arg("-color_primaries")
        .arg("bt709")
        .arg("-color_trc")
        .arg("bt709")
        .arg("-colorspace")
        .arg("bt709");
    if pcm_audio {
        command
            .args(["-c:a", "pcm_s16le", "-ar", "48000", "-ac", "2"])
            .args(["-video_track_timescale", &fps.numerator.to_string()]);
    } else {
        command
            .args(["-c:a", "aac", "-b:a", "384k", "-ar", "48000", "-ac", "2"])
            .args(["-movflags", "+faststart"]);
    }
    command
        .arg("-progress")
        .arg("pipe:1")
        .arg("-nostats")
        .arg(output);

    run_monitored_ffmpeg(
        control,
        command,
        encoder.label,
        progress_offset,
        progress_span,
        shared_rendered_us,
        total_target_seconds,
    )
    .await
}

struct GpuDirectExecution<'a> {
    control: &'a Arc<JobControl>,
    request: &'a RenderRequest,
    encoder: &'a EncoderConfig,
    gpu_kind: GpuPipelineKind,
    ffmpeg: &'a Path,
    spec: &'a GpuDirectSpec,
    output: &'a Path,
    shared_rendered_us: &'a Arc<AtomicU64>,
    total_target_seconds: f64,
}

async fn execute_gpu_direct_segment(exec: GpuDirectExecution<'_>) -> Result<bool> {
    let GpuDirectExecution {
        control,
        request,
        encoder,
        gpu_kind,
        ffmpeg,
        spec,
        output,
        shared_rendered_us,
        total_target_seconds,
    } = exec;

    let clip = &spec.clip;
    let seek = &spec.input_seek;
    let fps = request.fps();
    let (width, height) = request.dimensions();
    let fps_str = format!("{}/{}", fps.numerator, fps.denominator);
    let scale_needed = needs_scale(clip, (width, height));
    let deint_needed = needs_deinterlace(clip);

    let (hw_args, video_filter) = match gpu_kind {
        GpuPipelineKind::Qsv => {
            let mut vf = format!(
                "[0:v]trim=start={:.9}:end={:.9},setpts=PTS-STARTPTS",
                seek.filter_start, seek.filter_end
            );
            if deint_needed {
                vf.push_str(",deinterlace_qsv");
            }
            vf.push_str(&format!(",vpp_qsv=framerate={fps_str}:format=nv12"));
            if scale_needed {
                vf.push_str(&format!(":w={width}:h={height}"));
            }
            vf.push_str(",settb=AVTB[vout]");
            (["-hwaccel", "qsv", "-hwaccel_output_format", "qsv"], vf)
        }
        GpuPipelineKind::Cuda => {
            let mut vf = format!(
                "[0:v]trim=start={:.9}:end={:.9},setpts=PTS-STARTPTS",
                seek.filter_start, seek.filter_end
            );
            if deint_needed {
                vf.push_str(",yadif_cuda=mode=send_frame:deint=interlaced");
            }
            if scale_needed {
                vf.push_str(&format!(",scale_cuda={width}:{height}:format=nv12"));
            } else {
                vf.push_str(",scale_cuda=format=nv12");
            }
            vf.push_str(",settb=AVTB[vout]");
            (["-hwaccel", "cuda", "-hwaccel_output_format", "cuda"], vf)
        }
        GpuPipelineKind::Amf => {
            let mut vf = format!(
                "[0:v]trim=start={:.9}:end={:.9},setpts=PTS-STARTPTS",
                seek.filter_start, seek.filter_end
            );
            if scale_needed {
                vf.push_str(&format!(",vpp_amf=w={width}:h={height}:format=nv12"));
            } else {
                vf.push_str(",vpp_amf=format=nv12");
            }
            vf.push_str(",settb=AVTB[vout]");
            (
                ["-hwaccel", "d3d11va", "-hwaccel_output_format", "d3d11"],
                vf,
            )
        }
    };

    let filter_complex = format!(
        "{video_filter};[0:a]atrim=start={:.9}:end={:.9},asetpts=PTS-STARTPTS,aresample=48000:async=0:first_pts=0,aformat=sample_fmts=fltp:sample_rates=48000:channel_layouts=stereo[aout]",
        seek.filter_start, seek.filter_end
    );

    let mut command = Command::new(ffmpeg);
    tools::hide_console(&mut command);
    command
        .args(["-hide_banner", "-loglevel", "warning", "-y"])
        .args(hw_args);
    if let Some(ss) = seek.pre_ss {
        command.arg("-ss").arg(format!("{ss:.9}"));
    }
    if let Some(t) = seek.pre_t {
        command.arg("-t").arg(format!("{t:.9}"));
    }
    command
        .arg("-i")
        .arg(&clip.source_path)
        .args(["-filter_complex", &filter_complex])
        .args(["-map", "[vout]", "-map", "[aout]", "-c:v", encoder.codec])
        .args(encoder_args_with_rate(
            encoder,
            request.bitrate(),
            fps,
            false,
        ))
        .arg("-r")
        .arg(&fps_str)
        .args(["-c:a", "pcm_s16le", "-ar", "48000", "-ac", "2"])
        .args(["-video_track_timescale", &fps.numerator.to_string()])
        .args(["-progress", "pipe:1", "-nostats"])
        .arg(output);

    run_monitored_ffmpeg(
        control,
        command,
        encoder.label,
        0.0,
        0.95,
        Some(shared_rendered_us),
        total_target_seconds,
    )
    .await
}

struct PipelineRunContext<'a> {
    control: &'a Arc<JobControl>,
    request: &'a RenderRequest,
    encoder: &'a EncoderConfig,
    gpu_pipeline: Option<GpuPipelineKind>,
    ffmpeg: &'a Path,
    working: &'a Path,
    output: &'a Path,
}

async fn execute_single_ffmpeg(
    ctx: &PipelineRunContext<'_>,
    enable_input_seek: bool,
) -> Result<bool> {
    let &PipelineRunContext {
        control,
        request,
        encoder,
        ffmpeg,
        working,
        output,
        ..
    } = ctx;
    let fps = request.fps();
    let fps_str = format!("{}/{}", fps.numerator, fps.denominator);
    let font = tools::font().context("Noto Sans JP Blackが見つかりません。")?;
    let specs: Vec<GraphClipSpec> = request
        .clips
        .iter()
        .enumerate()
        .map(|(index, clip)| {
            let starts_band = index == 0 || !clip.join_with_previous;
            GraphClipSpec {
                clip: clip.clone(),
                show_title: starts_band,
                input_seek: compute_input_seek(clip, enable_input_seek),
            }
        })
        .collect();
    let graph = build_filter_graph_specs(FilterGraphParams {
        specs: &specs,
        resolution: request.resolution,
        dimensions: request.dimensions(),
        font_path: &font,
        working,
        fps: &fps_str,
        graph_file_name: "filter-graph.txt",
        title_prefix: "title",
    })?;
    let total = total_duration(&request.clips);
    let completed = execute_ffmpeg_specs(FfmpegSpecExecution {
        control,
        request,
        encoder,
        ffmpeg,
        specs: &specs,
        graph: &graph,
        output,
        pcm_audio: false,
        progress_offset: 0.0,
        progress_span: 0.999,
        shared_rendered_us: None,
        total_target_seconds: total,
    })
    .await?;
    if completed {
        control.record_and_emit_progress(RenderProgress {
            job_id: control.job_id.clone(),
            phase: "finalizing".to_string(),
            progress: 0.999,
            elapsed_seconds: control.elapsed_seconds(),
            eta_seconds: Some(0.0),
            encoder: Some(encoder.label.to_string()),
            message: "出力ファイルを確定しています。".to_string(),
        });
    }
    Ok(completed)
}

fn subclip_spec(
    clip: &ClipV1,
    offset_start: f64,
    offset_end: f64,
    show_title: bool,
    join_with_previous: bool,
) -> GraphClipSpec {
    let mut sub = clip.clone();
    let fps = sub.media.fps.value();
    let start_sec = clip.start_seconds() + offset_start;
    let end_sec = clip.start_seconds() + offset_end;
    sub.in_frame = (start_sec * fps).round().max(0.0) as u64;
    sub.out_frame_exclusive = (end_sec * fps).round().max((sub.in_frame + 1) as f64) as u64;
    sub.join_with_previous = join_with_previous;
    let mut seek = compute_input_seek(&sub, true);
    if let Some(pre_ss) = seek.pre_ss {
        let dur = (end_sec - start_sec).max(0.0);
        let preroll = start_sec - pre_ss;
        seek.filter_start = preroll;
        seek.filter_end = preroll + dur;
        seek.pre_t = Some(dur + preroll + 1.0);
    } else {
        seek.filter_start = start_sec;
        seek.filter_end = end_sec;
    }
    GraphClipSpec {
        clip: sub,
        show_title,
        input_seek: seek,
    }
}

fn can_use_gpu_direct(
    clip: &ClipV1,
    request: &RenderRequest,
    gpu_pipeline: Option<GpuPipelineKind>,
) -> bool {
    let Some(kind) = gpu_pipeline else {
        return false;
    };
    if !supports_gpu_decode(&clip.media.video_codec) {
        return false;
    }
    if clip.media.pixel_format != "yuv420p" {
        return false;
    }
    if clip.media.rotation_degrees.abs() > 0.01 {
        return false;
    }
    let (out_w, out_h) = request.dimensions();
    if clip.media.width == 0 || clip.media.height == 0 || out_w == 0 || out_h == 0 {
        return false;
    }
    let in_aspect = clip.media.width as f64 / clip.media.height as f64;
    let out_aspect = out_w as f64 / out_h as f64;
    if (in_aspect - out_aspect).abs() >= 0.01 {
        return false;
    }
    match kind {
        GpuPipelineKind::Qsv => true,
        GpuPipelineKind::Cuda => (clip.media.fps.value() - request.fps().value()).abs() < 0.05,
        GpuPipelineKind::Amf => {
            !needs_deinterlace(clip)
                && (clip.media.fps.value() - request.fps().value()).abs() < 0.05
        }
    }
}

fn plan_render_segments(
    request: &RenderRequest,
    gpu_pipeline: Option<GpuPipelineKind>,
) -> Option<Vec<SegmentJob>> {
    let groups = timeline::clip_groups(&request.clips);
    if groups.is_empty() {
        return None;
    }
    let has_split_boundary = groups.len() >= 3;
    let any_gpu_split = gpu_pipeline.is_some()
        && groups.iter().enumerate().any(|(g_idx, group)| {
            let trim_tail = if g_idx + 1 < groups.len() {
                TRANSITION_SECONDS
            } else {
                0.0
            };
            group.iter().enumerate().any(|(c_idx, clip)| {
                let len = clip.duration_seconds();
                let end_offset = if c_idx + 1 == group.len() {
                    len - trim_tail
                } else {
                    len
                };
                let body_start = if c_idx == 0 { 5.0 } else { 0.0 };
                let heavy_filter =
                    needs_scale(clip, request.dimensions()) || needs_deinterlace(clip);
                heavy_filter
                    && end_offset - body_start >= 3.0
                    && can_use_gpu_direct(clip, request, gpu_pipeline)
            })
        });

    if !has_split_boundary && !any_gpu_split {
        return None;
    }

    // 境界 0.5s の切り出しができる長さがあるかチェック
    if groups.len() >= 2 {
        for group in &groups {
            let first_dur = group.first()?.duration_seconds();
            let last_dur = group.last()?.duration_seconds();
            if first_dur < TRANSITION_SECONDS + 0.5 || last_dur < TRANSITION_SECONDS + 0.5 {
                return None;
            }
        }
    }

    let mut jobs = Vec::new();
    for (g_idx, group) in groups.iter().enumerate() {
        let trim_tail = if g_idx + 1 < groups.len() {
            TRANSITION_SECONDS
        } else {
            0.0
        };
        let mut head_specs = Vec::new();
        if g_idx > 0 {
            let prev_last = groups[g_idx - 1].last()?;
            let len = prev_last.duration_seconds();
            head_specs.push(subclip_spec(
                prev_last,
                len - TRANSITION_SECONDS,
                len,
                false,
                false,
            ));
        }

        let last_in_group = group.len() - 1;
        for (c_idx, clip) in group.iter().enumerate() {
            let len = clip.duration_seconds();
            let end_offset = if c_idx == last_in_group {
                len - trim_tail
            } else {
                len
            };
            let body_start = if c_idx == 0 { 5.0 } else { 0.0 };
            let heavy_filter = needs_scale(clip, request.dimensions()) || needs_deinterlace(clip);
            let can_gpu_body = heavy_filter
                && end_offset - body_start >= 3.0
                && can_use_gpu_direct(clip, request, gpu_pipeline);

            if c_idx == 0 {
                if can_gpu_body {
                    head_specs.push(subclip_spec(clip, 0.0, 5.0, true, false));
                    jobs.push(SegmentJob::FilterGraph(std::mem::take(&mut head_specs)));
                    let body = subclip_spec(clip, 5.0, end_offset, false, false);
                    jobs.push(SegmentJob::GpuDirect(Box::new(GpuDirectSpec {
                        clip: body.clip,
                        input_seek: body.input_seek,
                    })));
                } else {
                    head_specs.push(subclip_spec(clip, 0.0, end_offset, true, false));
                }
            } else if can_gpu_body {
                if !head_specs.is_empty() {
                    jobs.push(SegmentJob::FilterGraph(std::mem::take(&mut head_specs)));
                }
                let body = subclip_spec(clip, 0.0, end_offset, false, false);
                jobs.push(SegmentJob::GpuDirect(Box::new(GpuDirectSpec {
                    clip: body.clip,
                    input_seek: body.input_seek,
                })));
            } else {
                head_specs.push(subclip_spec(
                    clip,
                    0.0,
                    end_offset,
                    false,
                    !head_specs.is_empty(),
                ));
            }
        }
        if !head_specs.is_empty() {
            jobs.push(SegmentJob::FilterGraph(head_specs));
        }
    }

    if jobs.len() <= 1 && matches!(jobs.first(), Some(SegmentJob::FilterGraph(_))) {
        return None;
    }
    Some(jobs)
}

async fn concat_mov_segments(
    control: &Arc<JobControl>,
    ffmpeg: &Path,
    working: &Path,
    segment_paths: &[PathBuf],
    output: &Path,
    encoder_label: &str,
    fps: Rational,
) -> Result<bool> {
    if !control.wait_if_paused().await {
        return Ok(false);
    }
    let list_path = working.join("segments.txt");
    let mut contents = String::new();
    for path in segment_paths {
        let escaped = path.to_string_lossy().replace('\'', "'\\''");
        contents.push_str(&format!("file '{escaped}'\n"));
    }
    fs::write(&list_path, contents.as_bytes()).context("結合リストを作成できませんでした。")?;

    let video_bsf = format!(
        "h264_metadata=colour_primaries=1:transfer_characteristics=1:matrix_coefficients=1:video_full_range_flag=0,setts=time_base=1/{}:prescale=1:pts=PTS:dts=DTS:duration={}",
        fps.numerator, fps.denominator
    );
    let video_timescale = fps.numerator.to_string();

    let mut command = Command::new(ffmpeg);
    tools::hide_console(&mut command);
    command
        .args([
            "-hide_banner",
            "-loglevel",
            "warning",
            "-y",
            "-f",
            "concat",
            "-safe",
            "0",
            "-i",
        ])
        .arg(&list_path)
        .args([
            "-c:v",
            "copy",
            "-bsf:v",
            &video_bsf,
            "-color_primaries",
            "bt709",
            "-color_trc",
            "bt709",
            "-colorspace",
            "bt709",
            "-c:a",
            "aac",
            "-b:a",
            "384k",
            "-ar",
            "48000",
            "-ac",
            "2",
            "-video_track_timescale",
            &video_timescale,
            "-movflags",
            "+faststart",
        ])
        .arg(output)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    let mut child = command
        .spawn()
        .context("最終結合を起動できませんでした。")?;
    let _pid_guard = child.id().map(|pid| control.register_pid(pid));
    let mut stderr = child
        .stderr
        .take()
        .context("結合ログを取得できませんでした。")?;
    let reader = tokio::spawn(async move {
        let mut bytes = Vec::new();
        let _ = stderr.read_to_end(&mut bytes).await;
        String::from_utf8_lossy(&bytes).into_owned()
    });
    let status = tokio::select! {
        biased;
        _ = control.cancellation.cancelled() => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            let _ = reader.await;
            return Ok(false);
        }
        status = child.wait() => status.context("最終結合の終了を確認できませんでした。")?,
    };
    let stderr_text = reader.await.unwrap_or_default();
    if control.cancellation.is_cancelled() {
        return Ok(false);
    }
    anyhow::ensure!(
        status.success(),
        "セグメント結合に失敗しました: {}",
        stderr_text.trim()
    );
    let _ = encoder_label;
    Ok(true)
}

async fn execute_parallel_segments(
    ctx: &PipelineRunContext<'_>,
    segments: Vec<SegmentJob>,
) -> Result<bool> {
    let &PipelineRunContext {
        control,
        request,
        encoder,
        gpu_pipeline,
        ffmpeg,
        working,
        output,
    } = ctx;
    let font = tools::font().context("Noto Sans JP Blackが見つかりません。")?;
    let fps = request.fps();
    let fps_str = format!("{}/{}", fps.numerator, fps.denominator);
    let total = total_duration(&request.clips);
    let shared_us = Arc::new(AtomicU64::new(0));
    let parallelism = if encoder.codec == "libx264" {
        std::thread::available_parallelism()
            .map(|n| (n.get() / 2).clamp(2, 4))
            .unwrap_or(2)
    } else {
        1
    };
    let semaphore = Arc::new(Semaphore::new(parallelism));
    let mut segment_paths = Vec::with_capacity(segments.len());
    let mut join_set = JoinSet::new();

    for (seg_idx, job_item) in segments.into_iter().enumerate() {
        let seg_output = working.join(format!("seg-{seg_idx}.mov"));
        segment_paths.push(seg_output.clone());

        let fallback_graph = match &job_item {
            SegmentJob::FilterGraph(specs) => {
                let graph_name = format!("filter-graph-{seg_idx}.txt");
                let title_prefix = format!("title-{seg_idx}");
                Some(build_filter_graph_specs(FilterGraphParams {
                    specs,
                    resolution: request.resolution,
                    dimensions: request.dimensions(),
                    font_path: &font,
                    working,
                    fps: &fps_str,
                    graph_file_name: &graph_name,
                    title_prefix: &title_prefix,
                })?)
            }
            SegmentJob::GpuDirect(gpu_spec) => {
                let fallback_specs = vec![GraphClipSpec {
                    clip: gpu_spec.clip.clone(),
                    show_title: false,
                    input_seek: gpu_spec.input_seek,
                }];
                let graph_name = format!("filter-graph-{seg_idx}-fallback.txt");
                let title_prefix = format!("title-{seg_idx}");
                Some(build_filter_graph_specs(FilterGraphParams {
                    specs: &fallback_specs,
                    resolution: request.resolution,
                    dimensions: request.dimensions(),
                    font_path: &font,
                    working,
                    fps: &fps_str,
                    graph_file_name: &graph_name,
                    title_prefix: &title_prefix,
                })?)
            }
        };

        let permit_pool = Arc::clone(&semaphore);
        let ffmpeg_path = ffmpeg.to_path_buf();
        let req = request.clone();
        let enc = encoder.clone();
        let shared = Arc::clone(&shared_us);
        let ctrl = Arc::clone(control);

        join_set.spawn(async move {
            let _permit = permit_pool.acquire_owned().await.ok();
            if !ctrl.wait_if_paused().await {
                return Ok(false);
            }
            match job_item {
                SegmentJob::FilterGraph(specs) => {
                    execute_ffmpeg_specs(FfmpegSpecExecution {
                        control: &ctrl,
                        request: &req,
                        encoder: &enc,
                        ffmpeg: &ffmpeg_path,
                        specs: &specs,
                        graph: fallback_graph.as_deref().unwrap(),
                        output: &seg_output,
                        pcm_audio: true,
                        progress_offset: 0.0,
                        progress_span: 0.95,
                        shared_rendered_us: Some(&shared),
                        total_target_seconds: total,
                    })
                    .await
                }
                SegmentJob::GpuDirect(gpu_spec) => {
                    let kind = gpu_pipeline.expect("GpuDirect requires gpu_pipeline");
                    let gpu_res = execute_gpu_direct_segment(GpuDirectExecution {
                        control: &ctrl,
                        request: &req,
                        encoder: &enc,
                        gpu_kind: kind,
                        ffmpeg: &ffmpeg_path,
                        spec: &gpu_spec,
                        output: &seg_output,
                        shared_rendered_us: &shared,
                        total_target_seconds: total,
                    })
                    .await;
                    if gpu_res.is_err() && !ctrl.cancellation.is_cancelled() {
                        let _ = fs::remove_file(&seg_output);
                        let fallback_specs = vec![GraphClipSpec {
                            clip: gpu_spec.clip,
                            show_title: false,
                            input_seek: gpu_spec.input_seek,
                        }];
                        execute_ffmpeg_specs(FfmpegSpecExecution {
                            control: &ctrl,
                            request: &req,
                            encoder: &enc,
                            ffmpeg: &ffmpeg_path,
                            specs: &fallback_specs,
                            graph: fallback_graph.as_deref().unwrap(),
                            output: &seg_output,
                            pcm_audio: true,
                            progress_offset: 0.0,
                            progress_span: 0.95,
                            shared_rendered_us: Some(&shared),
                            total_target_seconds: total,
                        })
                        .await
                    } else {
                        gpu_res
                    }
                }
            }
        });
    }

    while let Some(joined) = join_set.join_next().await {
        match joined {
            Ok(Ok(true)) => {}
            Ok(Ok(false)) => {
                join_set.abort_all();
                return Ok(false);
            }
            Ok(Err(error)) => {
                join_set.abort_all();
                return Err(error);
            }
            Err(error) => {
                join_set.abort_all();
                anyhow::bail!("並列書き出しタスクが異常終了しました: {error}");
            }
        }
    }

    if !control.wait_if_paused().await {
        return Ok(false);
    }

    control.record_and_emit_progress(RenderProgress {
        job_id: control.job_id.clone(),
        phase: "finalizing".to_string(),
        progress: 0.96,
        elapsed_seconds: control.elapsed_seconds(),
        eta_seconds: Some(1.0),
        encoder: Some(encoder.label.to_string()),
        message: "出力ファイルを確定しています。".to_string(),
    });

    let concat_ok = concat_mov_segments(
        control,
        ffmpeg,
        working,
        &segment_paths,
        output,
        encoder.label,
        fps,
    )
    .await?;
    for path in &segment_paths {
        let _ = fs::remove_file(path);
    }
    if concat_ok {
        control.record_and_emit_progress(RenderProgress {
            job_id: control.job_id.clone(),
            phase: "finalizing".to_string(),
            progress: 0.999,
            elapsed_seconds: control.elapsed_seconds(),
            eta_seconds: Some(0.0),
            encoder: Some(encoder.label.to_string()),
            message: "出力ファイルを確定しています。".to_string(),
        });
    }
    Ok(concat_ok)
}

#[cfg(windows)]
fn replace_file(source: &Path, destination: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{
        MoveFileExW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
    };
    let source_wide = source
        .as_os_str()
        .encode_wide()
        .chain(Some(0))
        .collect::<Vec<_>>();
    let destination_wide = destination
        .as_os_str()
        .encode_wide()
        .chain(Some(0))
        .collect::<Vec<_>>();
    let result = unsafe {
        MoveFileExW(
            source_wide.as_ptr(),
            destination_wide.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    };
    if result == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(not(windows))]
fn replace_file(source: &Path, destination: &Path) -> io::Result<()> {
    if destination.exists() {
        fs::remove_file(destination)?;
    }
    fs::rename(source, destination)
}

fn backup_path(path: &Path, job_id: &str) -> PathBuf {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    path.with_file_name(format!("{name}.aov-backup-{job_id}"))
}

fn commit_outputs(outputs: &[(&Path, &Path)], job_id: &str) -> Result<()> {
    let mut backups = Vec::<(PathBuf, PathBuf)>::new();

    for (_, destination) in outputs {
        if destination.exists() {
            let backup = backup_path(destination, job_id);
            let _ = fs::remove_file(&backup);
            if let Err(error) = fs::rename(destination, &backup) {
                for (original, staged) in backups.iter().rev() {
                    let _ = replace_file(staged, original);
                }
                return Err(error).context("既存の出力ファイルを一時退避できませんでした。");
            }
            backups.push((destination.to_path_buf(), backup));
        }
    }

    let mut installed = Vec::<PathBuf>::new();
    for (partial, destination) in outputs {
        if let Err(error) = replace_file(partial, destination) {
            for path in installed.iter().rev() {
                let _ = fs::remove_file(path);
            }
            let _ = fs::remove_file(destination);
            for (original, staged) in backups.iter().rev() {
                let _ = replace_file(staged, original);
            }
            return Err(error).context("完成した出力ファイルを確定できませんでした。");
        }
        installed.push(destination.to_path_buf());
    }

    for (_, backup) in backups {
        let _ = fs::remove_file(backup);
    }
    Ok(())
}

async fn run_pipeline(ctx: &PipelineRunContext<'_>) -> Result<bool> {
    if let Some(segments) = plan_render_segments(ctx.request, ctx.gpu_pipeline) {
        let parallel_result = execute_parallel_segments(ctx, segments).await;
        match parallel_result {
            Ok(done) => return Ok(done),
            Err(_) if !ctx.control.cancellation.is_cancelled() => {
                let _ = fs::remove_file(ctx.output);
            }
            Err(error) => return Err(error),
        }
    }
    execute_single_ffmpeg(ctx, true).await
}

async fn run_job(control: Arc<JobControl>, request: RenderRequest) -> Result<RunOutcome> {
    let _sleep_guard = SleepGuard::acquire();
    let paths = validate_request(&request)?;
    let ffmpeg = tools::ffmpeg().context("FFmpegが見つかりません。")?;
    let _font = tools::font().context("Noto Sans JP Blackが見つかりません。")?;
    let working = working_directory(&control.job_id)?;
    let final_video = PathBuf::from(&paths.video);
    let final_chapters = PathBuf::from(&paths.chapters);
    let final_thumbnail = paths.thumbnail.as_ref().map(PathBuf::from);
    let partial_video = partial_path(&final_video);
    let partial_chapters = partial_path(&final_chapters);
    let partial_thumbnail = final_thumbnail.as_ref().map(|path| partial_path(path));
    let mut partials = vec![partial_video.clone(), partial_chapters.clone()];
    if let Some(path) = &partial_thumbnail {
        partials.push(path.clone());
    }
    let _artifact_guard = RenderArtifactsGuard {
        partials,
        working_directory: working.clone(),
    };
    for partial in [&partial_video, &partial_chapters] {
        let _ = fs::remove_file(partial);
    }
    if let Some(path) = &partial_thumbnail {
        let _ = fs::remove_file(path);
    }

    control.record_and_emit_progress(RenderProgress {
        job_id: control.job_id.clone(),
        phase: "preparing".to_string(),
        progress: 0.0,
        elapsed_seconds: control.elapsed_seconds(),
        eta_seconds: None,
        encoder: None,
        message: "GPUエンコーダーを確認しています。".to_string(),
    });
    if !control.wait_if_paused().await {
        return Ok(RunOutcome::Cancelled { encoder: None });
    }
    let capabilities = match detect_capabilities(&ffmpeg, &control.cancellation).await {
        Ok(caps) => caps,
        Err(error) if error.to_string() == "cancelled" => {
            return Ok(RunOutcome::Cancelled { encoder: None });
        }
        Err(error) => return Err(error),
    };
    let encoder = capabilities.encoder;
    if control.cancellation.is_cancelled() {
        return Ok(RunOutcome::Cancelled {
            encoder: Some(encoder.label.to_string()),
        });
    }

    fs::write(&partial_chapters, chapter_text(&request.clips).as_bytes())
        .context("チャプターテキストを作成できませんでした。")?;
    if let (Some(model), Some(destination)) = (&request.thumbnail, &partial_thumbnail) {
        if !control.wait_if_paused().await {
            return Ok(RunOutcome::Cancelled {
                encoder: Some(encoder.label.to_string()),
            });
        }
        control.record_and_emit_progress(RenderProgress {
            job_id: control.job_id.clone(),
            phase: "preparing".to_string(),
            progress: 0.0,
            elapsed_seconds: control.elapsed_seconds(),
            eta_seconds: None,
            encoder: Some(encoder.label.to_string()),
            message: "サムネイルを作成しています。".to_string(),
        });
        thumbnail::export(model, destination).await?;
    }
    if !control.wait_if_paused().await {
        return Ok(RunOutcome::Cancelled {
            encoder: Some(encoder.label.to_string()),
        });
    }

    let execution_result = run_pipeline(&PipelineRunContext {
        control: &control,
        request: &request,
        encoder: &encoder,
        gpu_pipeline: capabilities.gpu_pipeline,
        ffmpeg: &ffmpeg,
        working: &working,
        output: &partial_video,
    })
    .await;

    #[cfg(target_os = "macos")]
    let (completed, encoder) = if encoder.codec == "h264_videotoolbox" {
        let valid_output = if matches!(execution_result, Ok(true)) {
            let probe =
                crate::media::probe_paths(vec![partial_video.to_string_lossy().into_owned()])
                    .await
                    .remove(0);
            probe.media.is_some_and(|media| {
                media.video_codec == "h264"
                    && (media.width, media.height) == request.dimensions()
                    && (media.fps.value() - request.fps().value()).abs() < 0.001
            })
        } else {
            false
        };
        if control.cancellation.is_cancelled() || matches!(execution_result, Ok(false)) {
            (false, encoder)
        } else if valid_output {
            (true, encoder)
        } else {
            let encoder = EncoderConfig {
                codec: "libx264",
                label: "CPU（libx264）",
            };
            control.record_and_emit_progress(RenderProgress {
                job_id: control.job_id.clone(),
                phase: "preparing".into(),
                progress: 0.0,
                elapsed_seconds: control.elapsed_seconds(),
                eta_seconds: None,
                encoder: Some(encoder.label.into()),
                message: "VideoToolboxを利用できないため，CPUで書き出します。".into(),
            });
            let _ = fs::remove_file(&partial_video);
            let completed = run_pipeline(&PipelineRunContext {
                control: &control,
                request: &request,
                encoder: &encoder,
                gpu_pipeline: None,
                ffmpeg: &ffmpeg,
                working: &working,
                output: &partial_video,
            })
            .await?;
            (completed, encoder)
        }
    } else {
        (execution_result?, encoder)
    };
    #[cfg(not(target_os = "macos"))]
    let completed = execution_result?;

    if !completed {
        return Ok(RunOutcome::Cancelled {
            encoder: Some(encoder.label.to_string()),
        });
    }

    let mut outputs = vec![
        (partial_video.as_path(), final_video.as_path()),
        (partial_chapters.as_path(), final_chapters.as_path()),
    ];
    if let (Some(partial), Some(final_path)) = (&partial_thumbnail, &final_thumbnail) {
        outputs.push((partial.as_path(), final_path.as_path()));
    }
    commit_outputs(&outputs, &control.job_id)?;
    Ok(RunOutcome::Completed {
        encoder: encoder.label.to_string(),
        paths,
    })
}

pub async fn start(
    state: RenderState,
    request: RenderRequest,
    on_progress: ProgressCallback,
    on_finished: FinishedCallback,
) -> Result<RenderStarted> {
    validate_request(&request)?;
    let job_id = Uuid::new_v4().to_string();
    let control = JobControl::new(job_id.clone(), Some(on_progress));
    {
        let mut jobs = state.jobs.lock().await;
        anyhow::ensure!(jobs.is_empty(), "別の書き出しが進行中です。");
        jobs.insert(job_id.clone(), Arc::clone(&control));
    }
    let result_id = job_id.clone();
    let state_for_task = state.clone();
    tokio::spawn(async move {
        let result = run_job(control, request).await;
        let payload = match result {
            Ok(RunOutcome::Completed { encoder, paths }) => RenderFinished {
                job_id: result_id.clone(),
                status: "completed".to_string(),
                encoder: Some(encoder),
                output_paths: Some(paths),
                error: None,
            },
            Ok(RunOutcome::Cancelled { encoder }) => RenderFinished {
                job_id: result_id.clone(),
                status: "cancelled".to_string(),
                encoder,
                output_paths: None,
                error: None,
            },
            Err(error) => RenderFinished {
                job_id: result_id.clone(),
                status: "failed".to_string(),
                encoder: None,
                output_paths: None,
                error: Some(format!("{error:#}")),
            },
        };
        on_finished(payload);
        state_for_task.jobs.lock().await.remove(&result_id);
    });
    Ok(RenderStarted { job_id })
}

pub fn cleanup_cache() {
    if let Some(cache) = dirs::cache_dir() {
        let root = cache.join("ARTOFFICE-video-maker");
        if let Ok(entries) = fs::read_dir(&root) {
            for path in entries.filter_map(|entry| entry.ok().map(|entry| entry.path())) {
                let name = path.file_name().unwrap_or_default().to_string_lossy();
                if name.starts_with("render-") || name == "transition-previews" {
                    let _ = fs::remove_dir_all(path);
                }
            }
        }
    }
}

/// Exercise the actual job, cancellation and output transaction code in a packaged app.
pub async fn verify_packaged_runtime(directory: &Path) -> Result<()> {
    use crate::{
        media,
        models::{CropRectNormalized, ThumbnailV1},
    };
    use image::{Rgb, RgbImage};

    fs::create_dir_all(directory)?;
    let directory = fs::canonicalize(directory)?;
    let ffmpeg = tools::ffmpeg().context("Bundled FFmpeg is required")?;
    let ffprobe = tools::ffprobe().context("Bundled ffprobe is required")?;
    let font = tools::font().context("Bundled Noto Sans JP Black is required")?;
    let mut sources = Vec::new();
    for (index, color) in ["red", "green", "blue"].into_iter().enumerate() {
        let source = directory.join(format!("{}_日本語 バンド.mp4", index + 1));
        let mut cmd = Command::new(&ffmpeg);
        tools::hide_console(&mut cmd);
        let output = cmd
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
            ])
            .arg(format!("color=c={color}:s=640x360:r={OUTPUT_FPS}:d=2"))
            .args([
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:sample_rate=48000:duration=2",
                "-shortest",
                "-c:v",
                "mpeg4",
                "-q:v",
                "5",
                "-c:a",
                "aac",
                "-ac",
                "2",
            ])
            .arg(&source)
            .output()
            .await?;
        anyhow::ensure!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        sources.push(source.to_string_lossy().into_owned());
    }
    let mut clips = Vec::new();
    for (index, probe) in media::probe_paths(sources).await.into_iter().enumerate() {
        anyhow::ensure!(
            probe.error.is_none(),
            "Media probe failed: {:?}",
            probe.error
        );
        clips.push(ClipV1 {
            id: Uuid::new_v4().to_string(),
            source_path: probe.path,
            source_file_name: probe.file_name,
            fingerprint: probe.fingerprint,
            order: (index + 1) as u32,
            band_name: if index < 2 {
                "日本語バンド"
            } else {
                "次のバンド"
            }
            .to_string(),
            in_frame: 15,
            out_frame_exclusive: 75,
            media: probe.media.context("Missing media metadata")?,
            join_with_previous: index == 1,
            import_error: None,
        });
    }
    let source_image = directory.join("集合 写真.png");
    RgbImage::from_pixel(960, 540, Rgb([230, 30, 40])).save(&source_image)?;
    let prepared = thumbnail::prepare(&source_image.to_string_lossy()).await?;
    let thumbnail = ThumbnailV1 {
        source_path: prepared.source_path,
        preview_path: prepared.preview_path,
        source_width: prepared.source_width,
        source_height: prepared.source_height,
        exif_orientation: 1,
        output_format: Default::default(),
        zoom: 1.0,
        crop: CropRectNormalized {
            x: 0.0,
            y: 0.0,
            width: 1.0,
            height: 1.0,
        },
    };
    let mut encoders = Vec::new();
    for (resolution, name) in [(Resolution::P1080, "1080p"), (Resolution::P1440, "1440p")] {
        let request = RenderRequest {
            event_name: format!("移動後の確認 {name}"),
            output_directory: directory.to_string_lossy().into_owned(),
            resolution,
            frame_rate: crate::models::FrameRate::default(),
            clips: clips.clone(),
            thumbnail: Some(thumbnail.clone()),
            overwrite: false,
        };
        let control = JobControl::new(Uuid::new_v4().to_string(), None);
        let outcome = run_job(control, request.clone()).await?;
        let RunOutcome::Completed { encoder, paths } = outcome else {
            anyhow::bail!("Runtime verification unexpectedly cancelled")
        };
        encoders.push(encoder);
        let probe = media::probe_paths(vec![paths.video.clone()])
            .await
            .remove(0);
        let metadata = probe.media.context("Rendered video could not be probed")?;
        anyhow::ensure!(
            (metadata.width, metadata.height) == resolution.dimensions(),
            "Unexpected output dimensions"
        );
        anyhow::ensure!(
            metadata.video_codec == "h264" && metadata.audio_codec.as_deref() == Some("aac"),
            "Unexpected output codec"
        );
        anyhow::ensure!(
            (metadata.fps.value() - 60000.0 / 1001.0).abs() < 0.001,
            "Unexpected output frame rate"
        );
        anyhow::ensure!(
            (metadata.duration_seconds - total_duration(&clips)).abs() < 0.15,
            "Unexpected output duration"
        );
        let chapters = fs::read_to_string(paths.chapters)?;
        anyhow::ensure!(
            chapters.lines().count() == 2
                && chapters.contains("日本語バンド")
                && chapters.contains("次のバンド"),
            "Unexpected chapters"
        );
        let image = image::open(paths.thumbnail.context("Missing thumbnail")?)?;
        anyhow::ensure!(
            image.width() == 1920 && image.height() == 1080,
            "Unexpected thumbnail"
        );

        let cancel_id = Uuid::new_v4().to_string();
        let cancel_control = JobControl::new(cancel_id.clone(), None);
        cancel_control.cancel();
        let cancelled = run_job(
            cancel_control,
            RenderRequest {
                event_name: format!("cancel-{name}"),
                ..request.clone()
            },
        )
        .await?;
        anyhow::ensure!(
            matches!(cancelled, RunOutcome::Cancelled { .. }),
            "Cancellation failed"
        );
        let cancelled_paths = output_paths_for(&RenderRequest {
            event_name: format!("cancel-{name}"),
            ..request.clone()
        })?;
        anyhow::ensure!(
            !Path::new(&cancelled_paths.video).exists()
                && !partial_path(Path::new(&cancelled_paths.video)).exists(),
            "Cancelled output was left behind"
        );
        let cache = dirs::cache_dir()
            .context("Missing cache directory")?
            .join("ARTOFFICE-video-maker");
        anyhow::ensure!(
            !cache.join(format!("render-{cancel_id}")).exists(),
            "Cancelled cache was left behind"
        );
    }
    // Cancel a running FFmpeg child, rather than only cancelling encoder selection.
    let working = directory.join("cancel-working");
    fs::create_dir_all(&working)?;
    let request = RenderRequest {
        event_name: "cancel-process".into(),
        output_directory: directory.to_string_lossy().into_owned(),
        resolution: Resolution::P1440,
        frame_rate: crate::models::FrameRate::default(),
        clips,
        thumbnail: None,
        overwrite: false,
    };
    let output = directory.join("cancel-process.partial.mp4");
    let cancel_control = JobControl::new("runtime-cancel".into(), None);
    let cancel_clone = Arc::clone(&cancel_control);
    let task = tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        cancel_clone.cancel();
    });
    let completed = execute_single_ffmpeg(
        &PipelineRunContext {
            control: &cancel_control,
            request: &request,
            encoder: &EncoderConfig {
                codec: "libx264",
                label: "CPU（libx264）",
            },
            gpu_pipeline: None,
            ffmpeg: &ffmpeg,
            working: &working,
            output: &output,
        },
        true,
    )
    .await?;
    task.await?;
    anyhow::ensure!(!completed, "Running FFmpeg did not cancel");
    let _ = fs::remove_file(output);
    let _ = fs::remove_dir_all(&working);
    println!(
        "{}",
        serde_json::json!({
            "status": "passed", "ffmpeg": ffmpeg, "ffprobe": ffprobe, "font": font,
            "encoders": encoders, "resolutions": ["1080p", "1440p"],
            "joinedClips": true, "japaneseTitles": true, "thumbnail": true, "cancellation": true
        })
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::{
        env, fs,
        path::{Path, PathBuf},
        process::Command as StdCommand,
        sync::Arc,
    };

    use super::{
        build_filter_graph, build_filter_graph_specs, chapter_text, choose_encoder,
        compute_input_seek, detect_capabilities, encoder_args, execute_parallel_segments,
        execute_single_ffmpeg, plan_render_segments, safe_stem, total_duration, EncoderConfig,
        FilterGraphParams, GraphClipSpec, JobControl, PipelineRunContext, RenderState, SegmentJob,
        FILTER_FONT_FILE, OUTPUT_FPS,
    };
    use crate::models::{ClipV1, MediaInfo, ProjectV1, Rational, Resolution, SourceFingerprint};
    use crate::{media, project, tools};
    use tokio_util::sync::CancellationToken;

    #[tokio::test]
    async fn source_settings_render_at_original_size_and_rate() {
        let source = tools::fixture_path("sample.mp4").canonicalize().unwrap();
        let info = media::probe_one(&source).await.unwrap();
        let mut input = clip("Source", info.duration_seconds);
        input.source_path = source.to_string_lossy().into_owned();
        input.out_frame_exclusive = info.frame_count;
        input.media = info;
        let temp = tempfile::tempdir().unwrap();
        let request = crate::models::RenderRequest {
            event_name: "source".into(),
            output_directory: temp.path().to_string_lossy().into_owned(),
            resolution: Resolution::Source,
            frame_rate: crate::models::FrameRate::Source,
            clips: vec![input],
            thumbnail: None,
            overwrite: false,
        };
        let fps = request.fps();
        let graph = super::build_filter_graph_with_rate(
            &request.clips,
            request.resolution,
            request.dimensions(),
            &tools::font().unwrap(),
            temp.path(),
            true,
            &format!("{}/{}", fps.numerator, fps.denominator),
        )
        .unwrap();
        let output = temp.path().join("output.mp4");
        let result = StdCommand::new(tools::ffmpeg().unwrap())
            .current_dir(temp.path())
            .args(["-hide_banner", "-loglevel", "error", "-i"])
            .arg(&source)
            .arg("-filter_complex_script")
            .arg(graph)
            .args([
                "-map", "[vout]", "-map", "[aout]", "-c:v", "libx264", "-c:a", "aac",
            ])
            .arg(&output)
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        let actual = media::probe_one(&output).await.unwrap();
        assert_eq!((actual.width, actual.height), (96, 64));
        assert!((actual.fps.value() - 30.0).abs() < 0.001);
        assert!((actual.duration_seconds - request.clips[0].media.duration_seconds).abs() < 0.1);
        let encoded = serde_json::to_value(&request).unwrap();
        assert_eq!(encoded["frameRate"], "source");
        let mut legacy = encoded;
        legacy.as_object_mut().unwrap().remove("frameRate");
        let legacy: crate::models::RenderRequest = serde_json::from_value(legacy).unwrap();
        assert!((legacy.fps().value() - 60000.0 / 1001.0).abs() < 0.001);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn sleep_inhibitor_is_reaped_after_the_job_guard_is_dropped() {
        let guard = super::SleepGuard::acquire();
        let child_id = guard
            .child
            .as_ref()
            .expect("caffeinate must start")
            .id()
            .to_string();
        let is_alive = || {
            StdCommand::new("/bin/kill")
                .args(["-0", &child_id])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .unwrap()
                .success()
        };
        assert!(is_alive());
        drop(guard);
        assert!(!is_alive());
    }

    fn clip(name: &str, seconds: f64) -> ClipV1 {
        let fps = Rational {
            numerator: 60000,
            denominator: 1001,
        };
        ClipV1 {
            id: name.to_string(),
            source_path: String::new(),
            source_file_name: String::new(),
            fingerprint: SourceFingerprint {
                size: 0,
                modified_unix_ms: 0,
            },
            order: 1,
            band_name: name.to_string(),
            in_frame: 0,
            out_frame_exclusive: (seconds * fps.value()).round() as u64,
            media: MediaInfo {
                duration_seconds: seconds,
                width: 1920,
                height: 1080,
                fps,
                frame_count: (seconds * fps.value()).round() as u64,
                video_codec: "h264".to_string(),
                pixel_format: "yuv420p".to_string(),
                color_space: Some("bt709".to_string()),
                audio_codec: Some("aac".to_string()),
                sample_rate: Some(48000),
                channels: Some(2),
                has_audio: true,
                needs_conversion: false,
                conversion_reasons: Vec::new(),
                field_order: Some("progressive".to_string()),
                rotation_degrees: 0.0,
            },
            join_with_previous: false,
            import_error: None,
        }
    }

    #[test]
    fn omits_unnecessary_yadif_and_scale_filters_when_input_matches_output() {
        let Some(font) = tools::font() else { return };
        let temp = tempfile::tempdir().unwrap();
        let progressive_matching = clip("バンドA", 5.0);
        let graph = build_filter_graph(
            &[progressive_matching],
            Resolution::P1080,
            (1920, 1080),
            &font,
            temp.path(),
        )
        .unwrap();
        let text = fs::read_to_string(&graph).unwrap();
        assert!(!text.contains("yadif"));
        assert!(!text.contains("scale="));

        let mut interlaced_scaled = clip("バンドB", 5.0);
        interlaced_scaled.media.field_order = Some("tt".to_string());
        interlaced_scaled.media.width = 1280;
        interlaced_scaled.media.height = 720;
        let graph2 = build_filter_graph(
            &[interlaced_scaled],
            Resolution::P1080,
            (1920, 1080),
            &font,
            temp.path(),
        )
        .unwrap();
        let text2 = fs::read_to_string(&graph2).unwrap();
        assert!(text2.contains("yadif=deint=interlaced"));
        assert!(text2.contains("scale=1920:1080"));
    }

    #[tokio::test]
    async fn hybrid_input_seek_preserves_exact_trim_duration() {
        let Some(ffmpeg) = tools::ffmpeg() else {
            return;
        };
        let Some(_) = tools::font() else { return };
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("1_長尺.mp4");
        let generated = StdCommand::new(&ffmpeg)
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=s=640x360:r=30:d=12",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:sample_rate=48000:duration=12",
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
            .unwrap();
        assert!(generated.success());

        let info = media::probe_one(&source).await.unwrap();
        let mut target = clip("シークテスト", info.duration_seconds);
        target.source_path = source.to_string_lossy().into_owned();
        target.source_file_name = "1_長尺.mp4".to_string();
        target.in_frame = 180;
        target.out_frame_exclusive = 270;
        target.media = info;

        let seek = compute_input_seek(&target, true);
        assert!(seek.pre_ss.is_some());
        assert!((seek.filter_start - 3.0).abs() < 0.01);
        assert!((seek.filter_end - 6.0).abs() < 0.01);

        let working = temp.path().join("work");
        fs::create_dir_all(&working).unwrap();
        let output = temp.path().join("trimmed.mp4");
        let request = crate::models::RenderRequest {
            event_name: "seek".into(),
            output_directory: temp.path().to_string_lossy().into_owned(),
            resolution: Resolution::Source,
            frame_rate: crate::models::FrameRate::Source,
            clips: vec![target],
            thumbnail: None,
            overwrite: false,
        };
        let control = JobControl::new("seek-test".into(), None);
        let done = execute_single_ffmpeg(
            &PipelineRunContext {
                control: &control,
                request: &request,
                encoder: &EncoderConfig {
                    codec: "libx264",
                    label: "CPU（libx264）",
                },
                gpu_pipeline: None,
                ffmpeg: &ffmpeg,
                working: &working,
                output: &output,
            },
            true,
        )
        .await
        .unwrap();
        assert!(done);
        let probed = media::probe_one(&output).await.unwrap();
        assert!((probed.duration_seconds - 3.0).abs() < 0.1, "{probed:?}");
    }

    #[tokio::test]
    async fn parallel_segments_match_output_contract_across_three_bands() {
        let Some(ffmpeg) = tools::ffmpeg() else {
            return;
        };
        let Some(_) = tools::font() else { return };
        let temp = tempfile::tempdir().unwrap();
        let mut clips = Vec::new();
        for (index, (color, freq, name, join)) in [
            ("red", 440, "バンド1", false),
            ("green", 550, "バンド1", true),
            ("blue", 660, "バンド2", false),
            ("yellow", 770, "バンド3", false),
        ]
        .into_iter()
        .enumerate()
        {
            let source = temp.path().join(format!("{}_{}.mp4", index + 1, name));
            let status = StdCommand::new(&ffmpeg)
                .args([
                    "-hide_banner",
                    "-loglevel",
                    "error",
                    "-y",
                    "-f",
                    "lavfi",
                    "-i",
                ])
                .arg(format!("color=c={color}:s=640x360:r=60000/1001:d=2.5"))
                .args(["-f", "lavfi", "-i"])
                .arg(format!(
                    "sine=frequency={freq}:sample_rate=48000:duration=2.5"
                ))
                .args([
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
                .unwrap();
            assert!(status.success());
            let info = media::probe_one(&source).await.unwrap();
            let mut item = clip(name, info.duration_seconds);
            item.id = format!("clip-{index}");
            item.source_path = source.to_string_lossy().into_owned();
            item.source_file_name = source.file_name().unwrap().to_string_lossy().into_owned();
            item.out_frame_exclusive = info.frame_count;
            item.media = info;
            item.join_with_previous = join;
            clips.push(item);
        }

        let request = crate::models::RenderRequest {
            event_name: "parallel".into(),
            output_directory: temp.path().to_string_lossy().into_owned(),
            resolution: Resolution::P1080,
            frame_rate: crate::models::FrameRate::default(),
            clips: clips.clone(),
            thumbnail: None,
            overwrite: false,
        };
        let segments = plan_render_segments(&request, None).expect("3 bands must plan 3 segments");
        assert_eq!(segments.len(), 3);
        let encoder = choose_encoder(&ffmpeg, &CancellationToken::new())
            .await
            .unwrap();
        let working = temp.path().join("parallel-work");
        fs::create_dir_all(&working).unwrap();
        let output = temp.path().join("parallel.mp4");
        let control = JobControl::new("parallel-test".into(), None);
        let done = execute_parallel_segments(
            &PipelineRunContext {
                control: &control,
                request: &request,
                encoder: &encoder,
                gpu_pipeline: None,
                ffmpeg: &ffmpeg,
                working: &working,
                output: &output,
            },
            segments,
        )
        .await
        .unwrap();
        assert!(done);
        let actual = media::probe_one(&output).await.unwrap();
        assert_eq!(actual.video_codec, "h264");
        assert_eq!((actual.width, actual.height), (1920, 1080));
        assert_eq!(actual.audio_codec.as_deref(), Some("aac"));
        assert_eq!(actual.sample_rate, Some(48_000));
        assert_eq!(actual.channels, Some(2));
        assert!(
            (actual.fps.value() - 60000.0 / 1001.0).abs() < 0.01,
            "actual_fps={}/{} ({}) duration={}",
            actual.fps.numerator,
            actual.fps.denominator,
            actual.fps.value(),
            actual.duration_seconds
        );
        assert!(
            (actual.duration_seconds - total_duration(&clips)).abs() < 0.15,
            "actual={} expected={}",
            actual.duration_seconds,
            total_duration(&clips)
        );
        let probe_json = StdCommand::new(tools::ffprobe().unwrap())
            .args([
                "-v",
                "error",
                "-select_streams",
                "v:0",
                "-show_entries",
                "stream=avg_frame_rate,duration,nb_frames,color_space,color_transfer,color_primaries",
                "-of",
                "json",
            ])
            .arg(&output)
            .output()
            .unwrap();
        assert!(probe_json.status.success());
        let parsed: serde_json::Value = serde_json::from_slice(&probe_json.stdout).unwrap();
        let stream = &parsed["streams"][0];
        assert_eq!(stream["avg_frame_rate"], OUTPUT_FPS);
        let frame_count: f64 = stream["nb_frames"].as_str().unwrap().parse().unwrap();
        let duration: f64 = stream["duration"].as_str().unwrap().parse().unwrap();
        assert!(
            (duration - frame_count * 1001.0 / 60000.0).abs() < 0.0001,
            "Parallel concat must preserve exact frame timeline: {stream}"
        );
        assert_eq!(stream["color_space"], "bt709");
        assert_eq!(stream["color_transfer"], "bt709");
        assert_eq!(stream["color_primaries"], "bt709");
    }

    #[tokio::test]
    async fn gpu_direct_segment_pipeline_preserves_output_contract() {
        let Some(ffmpeg) = tools::ffmpeg() else {
            return;
        };
        let Some(_) = tools::font() else { return };
        let caps = detect_capabilities(&ffmpeg, &CancellationToken::new())
            .await
            .unwrap();
        if caps.gpu_pipeline.is_none() {
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("1_長尺GPU.mp4");
        let generated = StdCommand::new(&ffmpeg)
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=s=1920x1080:r=60000/1001:d=9.5",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:sample_rate=48000:duration=9.5",
                "-shortest",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-pix_fmt",
                "yuv420p",
                "-c:a",
                "aac",
            ])
            .arg(&source)
            .status()
            .unwrap();
        assert!(generated.success());

        let info = media::probe_one(&source).await.unwrap();
        let mut item = clip("GPU直結テスト", info.duration_seconds);
        item.source_path = source.to_string_lossy().into_owned();
        item.source_file_name = "1_長尺GPU.mp4".to_string();
        item.out_frame_exclusive = info.frame_count;
        item.media = info;

        let request = crate::models::RenderRequest {
            event_name: "gpu-direct".into(),
            output_directory: temp.path().to_string_lossy().into_owned(),
            resolution: Resolution::P1440,
            frame_rate: crate::models::FrameRate::default(),
            clips: vec![item],
            thumbnail: None,
            overwrite: false,
        };
        let segments = plan_render_segments(&request, caps.gpu_pipeline)
            .expect("9.5s 1080p->1440p clip must split into title + GpuDirect body");
        assert_eq!(segments.len(), 2);
        assert!(matches!(segments[0], SegmentJob::FilterGraph(_)));
        assert!(matches!(segments[1], SegmentJob::GpuDirect(_)));

        let working = temp.path().join("gpu-work");
        fs::create_dir_all(&working).unwrap();
        let output = temp.path().join("gpu-direct.mp4");
        let control = JobControl::new("gpu-direct-test".into(), None);
        if let SegmentJob::GpuDirect(ref gpu_spec) = segments[1] {
            let direct_only = temp.path().join("gpu-direct-only.mov");
            let shared = Arc::new(std::sync::atomic::AtomicU64::new(0));
            let ok = super::execute_gpu_direct_segment(super::GpuDirectExecution {
                control: &control,
                request: &request,
                encoder: &caps.encoder,
                gpu_kind: caps.gpu_pipeline.unwrap(),
                ffmpeg: &ffmpeg,
                spec: gpu_spec,
                output: &direct_only,
                shared_rendered_us: &shared,
                total_target_seconds: 9.5,
            })
            .await
            .expect("GpuDirect segment must succeed without falling back to CPU filter");
            assert!(ok);
        }
        let done = execute_parallel_segments(
            &PipelineRunContext {
                control: &control,
                request: &request,
                encoder: &caps.encoder,
                gpu_pipeline: caps.gpu_pipeline,
                ffmpeg: &ffmpeg,
                working: &working,
                output: &output,
            },
            segments,
        )
        .await
        .unwrap();
        assert!(done);

        let probe_json = StdCommand::new(tools::ffprobe().unwrap())
            .args([
                "-v",
                "error",
                "-show_entries",
                "stream=codec_type,codec_name,profile,width,height,pix_fmt,avg_frame_rate,duration,nb_frames,sample_rate,channels,color_space,color_transfer,color_primaries",
                "-of",
                "json",
            ])
            .arg(&output)
            .output()
            .unwrap();
        assert!(probe_json.status.success());
        let parsed: serde_json::Value = serde_json::from_slice(&probe_json.stdout).unwrap();
        let streams = parsed["streams"].as_array().unwrap();
        let video = streams.iter().find(|s| s["codec_type"] == "video").unwrap();
        let audio = streams.iter().find(|s| s["codec_type"] == "audio").unwrap();
        assert_eq!(video["codec_name"], "h264");
        assert_eq!(video["profile"], "High");
        assert_eq!(video["width"], 2560);
        assert_eq!(video["height"], 1440);
        assert_eq!(video["pix_fmt"], "yuv420p");
        assert_eq!(video["avg_frame_rate"], OUTPUT_FPS);
        let frame_count: f64 = video["nb_frames"].as_str().unwrap().parse().unwrap();
        let duration: f64 = video["duration"].as_str().unwrap().parse().unwrap();
        assert!(
            (duration - frame_count * 1001.0 / 60000.0).abs() < 0.0001,
            "Mixed FilterGraph + GpuDirect concat must preserve exact frame timeline: {video}"
        );
        assert_eq!(video["color_space"], "bt709");
        assert_eq!(video["color_transfer"], "bt709");
        assert_eq!(video["color_primaries"], "bt709");
        assert_eq!(audio["codec_name"], "aac");
        assert_eq!(audio["sample_rate"], "48000");
        assert_eq!(audio["channels"], 2);
    }

    #[tokio::test]
    async fn pause_and_resume_render_job_completes_valid_output() {
        let Some(ffmpeg) = tools::ffmpeg() else {
            return;
        };
        let Some(_) = tools::font() else { return };
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("1_ポーズテスト.mp4");
        let generated = StdCommand::new(&ffmpeg)
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=s=1280x720:r=60000/1001:d=4",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:sample_rate=48000:duration=4",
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
            .unwrap();
        assert!(generated.success());

        let info = media::probe_one(&source).await.unwrap();
        let mut item = clip("ポーズ", info.duration_seconds);
        item.source_path = source.to_string_lossy().into_owned();
        item.source_file_name = "1_ポーズテスト.mp4".to_string();
        item.out_frame_exclusive = info.frame_count;
        item.media = info;

        let out_dir = temp.path().join("out");
        fs::create_dir_all(&out_dir).unwrap();
        let state = RenderState::default();
        let (ptx, mut prx) = tokio::sync::mpsc::unbounded_channel();
        let (ftx, mut frx) = tokio::sync::mpsc::unbounded_channel();
        let started = super::start(
            state.clone(),
            crate::models::RenderRequest {
                event_name: "pause-resume".into(),
                output_directory: out_dir.to_string_lossy().into_owned(),
                resolution: Resolution::P1080,
                frame_rate: crate::models::FrameRate::default(),
                clips: vec![item],
                thumbnail: None,
                overwrite: true,
            },
            Arc::new(move |p| {
                let _ = ptx.send(p);
            }),
            Arc::new(move |f| {
                let _ = ftx.send(f);
            }),
        )
        .await
        .unwrap();

        // 書き出し進捗が始まるのを少し待ってから一時停止する
        while let Some(p) = prx.recv().await {
            if p.phase == "rendering" {
                break;
            }
        }
        assert!(state.pause(&started.job_id).await);
        let mut saw_paused = false;
        while let Ok(Some(p)) =
            tokio::time::timeout(std::time::Duration::from_secs(2), prx.recv()).await
        {
            if p.phase == "paused" {
                saw_paused = true;
                break;
            }
        }
        assert!(saw_paused, "Expected paused progress notification");

        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert!(state.resume(&started.job_id).await);

        let finished = tokio::time::timeout(std::time::Duration::from_secs(60), frx.recv())
            .await
            .expect("Render timed out after resume")
            .unwrap();
        assert_eq!(finished.status, "completed", "{:?}", finished.error);
        let video_path = finished.output_paths.unwrap().video;
        let probed = media::probe_one(Path::new(&video_path)).await.unwrap();
        assert!((probed.duration_seconds - 4.0).abs() < 0.2);
    }

    #[tokio::test]
    async fn cancel_while_paused_cleans_up_without_hanging() {
        let Some(ffmpeg) = tools::ffmpeg() else {
            return;
        };
        let Some(_) = tools::font() else { return };
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("1_ポーズ中止.mp4");
        let generated = StdCommand::new(&ffmpeg)
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=s=1280x720:r=60000/1001:d=5",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:sample_rate=48000:duration=5",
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
            .unwrap();
        assert!(generated.success());

        let info = media::probe_one(&source).await.unwrap();
        let mut item = clip("ポーズ中止", info.duration_seconds);
        item.source_path = source.to_string_lossy().into_owned();
        item.source_file_name = "1_ポーズ中止.mp4".to_string();
        item.out_frame_exclusive = info.frame_count;
        item.media = info;

        let out_dir = temp.path().join("out");
        fs::create_dir_all(&out_dir).unwrap();
        let state = RenderState::default();
        let (ptx, mut prx) = tokio::sync::mpsc::unbounded_channel();
        let (ftx, mut frx) = tokio::sync::mpsc::unbounded_channel();
        let started = super::start(
            state.clone(),
            crate::models::RenderRequest {
                event_name: "pause-cancel".into(),
                output_directory: out_dir.to_string_lossy().into_owned(),
                resolution: Resolution::P1080,
                frame_rate: crate::models::FrameRate::default(),
                clips: vec![item],
                thumbnail: None,
                overwrite: true,
            },
            Arc::new(move |p| {
                let _ = ptx.send(p);
            }),
            Arc::new(move |f| {
                let _ = ftx.send(f);
            }),
        )
        .await
        .unwrap();

        while let Some(p) = prx.recv().await {
            if p.phase == "rendering" {
                break;
            }
        }
        assert!(state.pause(&started.job_id).await);
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        assert!(state.cancel(&started.job_id).await);

        let finished = tokio::time::timeout(std::time::Duration::from_secs(10), frx.recv())
            .await
            .expect("Cancelled render hung while paused")
            .unwrap();
        assert_eq!(finished.status, "cancelled", "{:?}", finished.error);
        assert!(!out_dir.join("pause-cancel.mp4").exists());
        assert!(!out_dir.join("pause-cancel.partial.mp4").exists());
    }

    #[test]
    fn png_thumbnail_paths_include_existing_file_in_overwrite_check() {
        use crate::models::{CropRectNormalized, RenderRequest, ThumbnailFormat, ThumbnailV1};
        let temp = tempfile::tempdir().unwrap();
        let thumbnail = ThumbnailV1 {
            source_path: "group.png".into(),
            preview_path: "preview.jpg".into(),
            source_width: 96,
            source_height: 64,
            exif_orientation: 1,
            zoom: 1.0,
            crop: CropRectNormalized {
                x: 0.0,
                y: 0.0,
                width: 1.0,
                height: 1.0,
            },
            output_format: ThumbnailFormat::Png,
        };
        let request = RenderRequest {
            event_name: "ライブ".into(),
            output_directory: temp.path().to_string_lossy().into_owned(),
            resolution: Resolution::P1080,
            frame_rate: crate::models::FrameRate::default(),
            clips: vec![],
            thumbnail: Some(thumbnail),
            overwrite: false,
        };
        let first = super::output_paths_for(&request).unwrap();
        let path = first.thumbnail.unwrap();
        assert!(path.ends_with("_サムネイル.png"));
        fs::write(&path, b"existing").unwrap();
        let second = super::output_paths_for(&request).unwrap();
        assert_eq!(second.existing, vec![path]);
    }

    #[test]
    fn chapters_account_for_crossfade_and_floor_seconds() {
        let clips = vec![clip("MOSHIMO", 20.8), clip("Mrs. GREEN APPLE", 30.2)];
        assert_eq!(
            chapter_text(&clips),
            "0:00:00 MOSHIMO\r\n0:00:20 Mrs. GREEN APPLE\r\n"
        );
        assert!((total_duration(&clips) - 50.5).abs() < 0.05);
    }

    #[test]
    fn joined_parts_share_one_chapter_without_crossfade() {
        let first = clip("分割バンド", 10.0);
        let mut continuation = clip("分割バンド", 8.0);
        continuation.id = "part-2".to_string();
        continuation.join_with_previous = true;
        let next = clip("次のバンド", 20.0);
        let clips = vec![first, continuation, next];

        assert_eq!(
            chapter_text(&clips),
            "0:00:00 分割バンド\r\n0:00:17 次のバンド\r\n"
        );
        assert!((total_duration(&clips) - 37.5).abs() < 0.05);
    }

    #[test]
    fn sanitizes_windows_file_names() {
        assert_eq!(safe_stem("8月:ライブ?"), "8月_ライブ_");
        assert_eq!(safe_stem("CON"), "_CON");
    }

    #[test]
    fn filter_graph_uses_ascii_relative_title_assets() {
        let Some(source_font) = tools::font() else {
            return;
        };
        let temp = tempfile::tempdir().unwrap();
        let non_ascii_directory = temp.path().join("日本語のフォルダー");
        fs::create_dir_all(&non_ascii_directory).unwrap();
        let non_ascii_font = non_ascii_directory.join(FILTER_FONT_FILE);
        fs::copy(&source_font, &non_ascii_font).unwrap();
        let working = temp.path().join("working");
        fs::create_dir_all(&working).unwrap();

        let graph = build_filter_graph(
            &[clip("サカナクション 1", 3.0)],
            Resolution::P1080,
            (640, 360),
            &non_ascii_font,
            &working,
        )
        .unwrap();
        let contents = fs::read_to_string(graph).unwrap();

        assert!(contents.contains("fontfile='NotoSansJP-Black.ttf'"));
        assert!(contents.contains("textfile='title-0.txt'"));
        assert!(!contents.contains("日本語のフォルダー"));
        assert_eq!(
            fs::read(working.join(FILTER_FONT_FILE)).unwrap(),
            fs::read(non_ascii_font).unwrap()
        );
        assert_eq!(
            fs::read_to_string(working.join("title-0.txt")).unwrap(),
            "サカナクション 1"
        );
    }

    #[tokio::test]
    async fn ffmpeg_filter_graph_smoke_test() {
        let Some(ffmpeg) = tools::ffmpeg() else {
            return;
        };
        let Some(font) = tools::font() else { return };
        let temp = tempfile::tempdir().unwrap();
        let mut clips = Vec::new();
        for (index, (color, frequency, name)) in [
            ("red", 440, "バンドA"),
            ("green", 550, "バンドA-part2"),
            ("blue", 660, "Band_B"),
        ]
        .into_iter()
        .enumerate()
        {
            let extension = ["mkv", "mov", "avi"][index];
            let source = temp
                .path()
                .join(format!("{}_{}.{extension}", index + 1, name));
            let status = StdCommand::new(&ffmpeg)
                .args([
                    "-hide_banner",
                    "-loglevel",
                    "error",
                    "-y",
                    "-f",
                    "lavfi",
                    "-i",
                ])
                .arg(format!("color=c={color}:s=640x360:r=60000/1001:d=3"))
                .args(["-f", "lavfi", "-i"])
                .arg(format!(
                    "sine=frequency={frequency}:sample_rate=48000:duration=3"
                ))
                .args(["-shortest", "-c:v", "mpeg4", "-q:v", "5", "-c:a", "aac"])
                .arg(&source)
                .status()
                .unwrap();
            assert!(status.success());
            let mut value = clip(name, 3.0);
            if index == 1 {
                value.band_name = "バンドA".to_string();
                value.join_with_previous = true;
            }
            value.media.width = 640;
            value.media.height = 360;
            value.source_path = source.to_string_lossy().into_owned();
            value.source_file_name = source.file_name().unwrap().to_string_lossy().into_owned();
            clips.push(value);
        }

        let graph =
            build_filter_graph(&clips, Resolution::P1080, (640, 360), &font, temp.path()).unwrap();
        let graph_text = fs::read_to_string(&graph).unwrap();
        assert!(graph_text.contains("concat=n=2:v=1:a=0"));
        assert!(graph_text.contains("concat=n=2:v=0:a=1"));
        assert!(graph_text.contains("xfade=transition=fade"));
        assert!(graph_text.contains("textfile='title-0.txt'"));
        assert!(!graph_text.contains("textfile='title-1.txt'"));
        assert!(graph_text.contains("textfile='title-2.txt'"));
        let encoder = choose_encoder(&ffmpeg, &CancellationToken::new())
            .await
            .unwrap();
        println!("encoder={}", encoder.label);
        let output = temp.path().join("smoke.mp4");
        let mut command = StdCommand::new(&ffmpeg);
        command.current_dir(temp.path());
        command.args(["-hide_banner", "-loglevel", "error", "-y"]);
        for clip in &clips {
            command.arg("-i").arg(&clip.source_path);
        }
        command
            .arg("-filter_complex_script")
            .arg(&graph)
            .args(["-map", "[vout]", "-map", "[aout]", "-c:v", encoder.codec])
            .args(encoder_args(&encoder, Resolution::P1080, Some(2_000_000)))
            .args([
                "-r",
                "60000/1001",
                "-pix_fmt",
                "yuv420p",
                "-c:a",
                "aac",
                "-b:a",
                "192k",
                "-movflags",
                "+faststart",
            ])
            .arg(&output);
        let result = command.output().unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        assert!(output.metadata().unwrap().len() > 10_000);
        if let Some(ffprobe) = tools::ffprobe() {
            let probe = StdCommand::new(ffprobe)
                .args([
                    "-v",
                    "error",
                    "-show_entries",
                    "format=duration",
                    "-of",
                    "default=noprint_wrappers=1:nokey=1",
                ])
                .arg(&output)
                .output()
                .unwrap();
            assert!(probe.status.success());
            let actual_duration: f64 = String::from_utf8_lossy(&probe.stdout)
                .trim()
                .parse()
                .unwrap();
            assert!((actual_duration - total_duration(&clips)).abs() < 0.15);
        }
        let _ = build_filter_graph_specs(FilterGraphParams {
            specs: &[GraphClipSpec {
                clip: clips[0].clone(),
                show_title: false,
                input_seek: compute_input_seek(&clips[0], false),
            }],
            resolution: Resolution::P1080,
            dimensions: (640, 360),
            font_path: &font,
            working: temp.path(),
            fps: OUTPUT_FPS,
            graph_file_name: "unused.txt",
            title_prefix: "u",
        });
    }

    #[tokio::test]
    #[ignore = "slow full-resolution FFmpeg output contract test"]
    async fn ffmpeg_output_resolution_contract_test() {
        let Some(ffmpeg) = tools::ffmpeg() else {
            return;
        };
        let Some(ffprobe) = tools::ffprobe() else {
            return;
        };
        if tools::font().is_none() {
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let mut clips = Vec::new();
        for (index, (color, frequency, name)) in [("red", 440, "バンドA"), ("blue", 660, "バンドB")]
            .into_iter()
            .enumerate()
        {
            let source = temp.path().join(format!("{}_{}.mp4", index + 1, name));
            let status = StdCommand::new(&ffmpeg)
                .args([
                    "-hide_banner",
                    "-loglevel",
                    "error",
                    "-y",
                    "-f",
                    "lavfi",
                    "-i",
                ])
                .arg(format!("color=c={color}:s=640x360:r=60000/1001:d=1"))
                .args(["-f", "lavfi", "-i"])
                .arg(format!(
                    "sine=frequency={frequency}:sample_rate=48000:duration=1"
                ))
                .args(["-shortest", "-c:v", "mpeg4", "-q:v", "5", "-c:a", "aac"])
                .arg(&source)
                .status()
                .unwrap();
            assert!(status.success());
            let mut value = clip(name, 1.0);
            value.media.width = 640;
            value.media.height = 360;
            value.source_path = source.to_string_lossy().into_owned();
            value.source_file_name = source.file_name().unwrap().to_string_lossy().into_owned();
            clips.push(value);
        }

        for (resolution, stem) in [
            (Resolution::P1080, "contract-1080p"),
            (Resolution::P1440, "contract-1440p"),
        ] {
            #[cfg(target_os = "macos")]
            let output = {
                let control = JobControl::new(uuid::Uuid::new_v4().to_string(), None);
                let outcome = super::run_job(
                    control,
                    crate::models::RenderRequest {
                        event_name: stem.into(),
                        output_directory: temp.path().to_string_lossy().into_owned(),
                        resolution,
                        frame_rate: crate::models::FrameRate::default(),
                        clips: clips.clone(),
                        thumbnail: None,
                        overwrite: false,
                    },
                )
                .await
                .unwrap();
                let super::RunOutcome::Completed { encoder, paths } = outcome else {
                    panic!("The render contract unexpectedly cancelled")
                };
                println!("encoder={encoder}; resolution={stem}");
                PathBuf::from(paths.video)
            };
            // Keep the Windows contract independent of the Tauri GUI runtime.
            #[cfg(not(target_os = "macos"))]
            let output = {
                let encoder = choose_encoder(&ffmpeg, &CancellationToken::new())
                    .await
                    .unwrap();
                println!("encoder={}; resolution={stem}", encoder.label);
                let working = temp.path().join(stem);
                fs::create_dir_all(&working).unwrap();
                let graph = build_filter_graph(
                    &clips,
                    resolution,
                    resolution.dimensions(),
                    &tools::font().unwrap(),
                    &working,
                )
                .unwrap();
                let output = temp.path().join(format!("{stem}.mp4"));
                let mut command = StdCommand::new(&ffmpeg);
                command.current_dir(&working);
                command.args(["-hide_banner", "-loglevel", "error", "-y"]);
                for clip in &clips {
                    command.arg("-i").arg(&clip.source_path);
                }
                let rendered = command
                    .arg("-filter_complex_script")
                    .arg(graph)
                    .args(["-map", "[vout]", "-map", "[aout]", "-c:v", encoder.codec])
                    .args(encoder_args(&encoder, resolution, None))
                    .args([
                        "-r",
                        OUTPUT_FPS,
                        "-pix_fmt",
                        "yuv420p",
                        "-color_primaries",
                        "bt709",
                        "-color_trc",
                        "bt709",
                        "-colorspace",
                        "bt709",
                        "-c:a",
                        "aac",
                        "-b:a",
                        "384k",
                        "-ar",
                        "48000",
                        "-ac",
                        "2",
                        "-movflags",
                        "+faststart",
                    ])
                    .arg(&output)
                    .output()
                    .unwrap();
                assert!(
                    rendered.status.success(),
                    "{}",
                    String::from_utf8_lossy(&rendered.stderr)
                );
                output
            };

            let probe = StdCommand::new(&ffprobe)
                .args([
                    "-v",
                    "error",
                    "-show_entries",
                    "stream=codec_type,codec_name,profile,width,height,pix_fmt,avg_frame_rate,duration,nb_frames,sample_rate,channels,color_space,color_transfer,color_primaries",
                    "-of",
                    "json",
                ])
                .arg(&output)
                .output()
                .unwrap();
            assert!(probe.status.success());
            let metadata: serde_json::Value = serde_json::from_slice(&probe.stdout).unwrap();
            println!("{stem}: {metadata}");
            let streams = metadata["streams"].as_array().unwrap();
            let video = streams
                .iter()
                .find(|stream| stream["codec_type"] == "video")
                .unwrap();
            let audio = streams
                .iter()
                .find(|stream| stream["codec_type"] == "audio")
                .unwrap();
            let (expected_width, expected_height) = resolution.dimensions();
            assert_eq!(video["codec_name"], "h264");
            assert_eq!(video["profile"], "High");
            assert_eq!(video["width"], expected_width);
            assert_eq!(video["height"], expected_height);
            assert_eq!(video["pix_fmt"], "yuv420p");
            assert_eq!(video["avg_frame_rate"], OUTPUT_FPS);
            let frame_count: f64 = video["nb_frames"].as_str().unwrap().parse().unwrap();
            let duration: f64 = video["duration"].as_str().unwrap().parse().unwrap();
            assert!(
                (duration - frame_count * 1001.0 / 60000.0).abs() < 0.0001,
                "Frame durations must preserve the complete presentation timeline: {video}"
            );
            assert_eq!(video["color_space"], "bt709");
            assert_eq!(video["color_transfer"], "bt709");
            assert_eq!(video["color_primaries"], "bt709");
            assert_eq!(audio["codec_name"], "aac");
            assert_eq!(audio["sample_rate"], "48000");
            assert_eq!(audio["channels"], 2);
        }
    }

    fn band_name_from_path(path: &Path) -> String {
        path.file_stem()
            .and_then(|value| value.to_str())
            .and_then(|value| value.split_once('_'))
            .map(|(_, band_name)| band_name.to_string())
            .expect("acceptance file name must use order_band-name.mp4")
    }

    #[tokio::test]
    #[ignore = "requires user-supplied real MP4 files"]
    async fn real_media_acceptance_test() {
        let source_paths = [
            env::var("AOV_ACCEPTANCE_CLIP_1").expect("AOV_ACCEPTANCE_CLIP_1 is required"),
            env::var("AOV_ACCEPTANCE_CLIP_2").expect("AOV_ACCEPTANCE_CLIP_2 is required"),
        ];
        let event_name =
            env::var("AOV_ACCEPTANCE_EVENT").expect("AOV_ACCEPTANCE_EVENT is required");
        let output_directory = PathBuf::from(
            env::var("AOV_ACCEPTANCE_OUTPUT_DIR").expect("AOV_ACCEPTANCE_OUTPUT_DIR is required"),
        );
        fs::create_dir_all(&output_directory).unwrap();

        let probes = media::probe_paths(source_paths.to_vec()).await;
        assert_eq!(probes.len(), 2);
        let mut clips = Vec::with_capacity(2);
        for (index, probe) in probes.into_iter().enumerate() {
            assert!(probe.error.is_none(), "{}", probe.error.unwrap_or_default());
            let media = probe.media.expect("media metadata is required");
            assert_eq!((media.width, media.height), (1920, 1080));
            assert!((media.fps.value() - 60000.0 / 1001.0).abs() < 0.001);
            assert_eq!(media.video_codec, "h264");
            assert_eq!(media.pixel_format, "yuv420p");
            assert_eq!(media.audio_codec.as_deref(), Some("aac"));
            assert_eq!(media.sample_rate, Some(48_000));
            assert_eq!(media.channels, Some(2));
            assert!(!media.needs_conversion);

            let in_frame = if index == 0 { 300 } else { 600 };
            let segment_frames = (8.0 * media.fps.value()).round() as u64;
            let out_frame_exclusive = in_frame + segment_frames;
            assert!(out_frame_exclusive < media.frame_count);
            let source_path = PathBuf::from(&probe.path);
            clips.push(ClipV1 {
                id: format!("acceptance-{}", index + 1),
                source_path: probe.path,
                source_file_name: probe.file_name,
                fingerprint: probe.fingerprint,
                order: (index + 1) as u32,
                band_name: band_name_from_path(&source_path),
                in_frame,
                out_frame_exclusive,
                media,
                join_with_previous: false,
                import_error: None,
            });
        }

        assert_eq!(clips[0].band_name, "SHISHAMO 1");
        assert_eq!(clips[1].band_name, "aiko 2");
        let project_model = ProjectV1 {
            schema_version: 1,
            app_version: "0.1.0".to_string(),
            event_name: event_name.clone(),
            clips: clips.clone(),
            output_resolution: Resolution::P1080,
            output_frame_rate: crate::models::FrameRate::default(),
            transition_ms: 500,
            thumbnail: None,
            output_directory: None,
        };
        let project_path = output_directory.join(format!("{event_name}.aovproj"));
        project::write(project_path.to_str().unwrap(), &project_model).unwrap();
        let reloaded = project::read(project_path.to_str().unwrap()).unwrap();
        assert_eq!(reloaded.event_name, event_name);
        assert_eq!(reloaded.clips.len(), 2);

        let ffmpeg = tools::ffmpeg().expect("FFmpeg is required");
        let ffprobe = tools::ffprobe().expect("FFprobe is required");
        let font = tools::font().expect("Noto Sans JP Black is required");
        let working = output_directory.join("working");
        fs::create_dir_all(&working).unwrap();
        let graph = build_filter_graph(
            &clips,
            Resolution::P1080,
            Resolution::P1080.dimensions(),
            &font,
            &working,
        )
        .unwrap();
        let encoder = choose_encoder(&ffmpeg, &CancellationToken::new())
            .await
            .unwrap();
        let output = output_directory.join(format!("{event_name}.mp4"));
        let chapters_path = output_directory.join(format!("{event_name}_チャプター.txt"));
        fs::write(&chapters_path, chapter_text(&clips).as_bytes()).unwrap();

        let mut command = StdCommand::new(&ffmpeg);
        command.current_dir(&working);
        command.args(["-hide_banner", "-loglevel", "warning", "-y"]);
        for clip in &clips {
            command.arg("-i").arg(&clip.source_path);
        }
        command
            .arg("-filter_complex_script")
            .arg(&graph)
            .args(["-map", "[vout]", "-map", "[aout]", "-c:v", encoder.codec])
            .args(encoder_args(&encoder, Resolution::P1080, None))
            .args([
                "-r",
                OUTPUT_FPS,
                "-pix_fmt",
                "yuv420p",
                "-color_primaries",
                "bt709",
                "-color_trc",
                "bt709",
                "-colorspace",
                "bt709",
                "-c:a",
                "aac",
                "-b:a",
                "384k",
                "-ar",
                "48000",
                "-ac",
                "2",
                "-movflags",
                "+faststart",
            ])
            .arg(&output);
        let rendered = command.output().unwrap();
        assert!(
            rendered.status.success(),
            "{}",
            String::from_utf8_lossy(&rendered.stderr)
        );

        let probe = StdCommand::new(&ffprobe)
            .args([
                "-v",
                "error",
                "-show_entries",
                "format=duration:stream=codec_type,codec_name,profile,width,height,pix_fmt,avg_frame_rate,sample_rate,channels,color_space,color_transfer,color_primaries",
                "-of",
                "json",
            ])
            .arg(&output)
            .output()
            .unwrap();
        assert!(probe.status.success());
        let metadata: serde_json::Value = serde_json::from_slice(&probe.stdout).unwrap();
        let streams = metadata["streams"].as_array().unwrap();
        let video = streams
            .iter()
            .find(|stream| stream["codec_type"] == "video")
            .unwrap();
        let audio = streams
            .iter()
            .find(|stream| stream["codec_type"] == "audio")
            .unwrap();
        assert_eq!(video["codec_name"], "h264");
        assert_eq!(video["profile"], "High");
        assert_eq!(video["width"], 2560);
        assert_eq!(video["height"], 1440);
        assert_eq!(video["pix_fmt"], "yuv420p");
        assert_eq!(video["avg_frame_rate"], OUTPUT_FPS);
        assert_eq!(video["color_space"], "bt709");
        assert_eq!(audio["codec_name"], "aac");
        assert_eq!(audio["sample_rate"], "48000");
        assert_eq!(audio["channels"], 2);
        let actual_duration = metadata["format"]["duration"]
            .as_str()
            .unwrap()
            .parse::<f64>()
            .unwrap();
        assert!((actual_duration - total_duration(&clips)).abs() < 0.1);
        assert_eq!(
            fs::read_to_string(&chapters_path).unwrap(),
            "0:00:00 SHISHAMO 1\r\n0:00:07 aiko 2\r\n"
        );

        let frames_directory = output_directory.join("frames");
        fs::create_dir_all(&frames_directory).unwrap();
        for (label, seconds) in [
            ("0000ms", "0.00"),
            ("0500ms", "0.50"),
            ("4500ms", "4.50"),
            ("5000ms", "5.00"),
            ("transition-7750ms", "7.75"),
            ("after-transition-8050ms", "8.05"),
        ] {
            let frame_path = frames_directory.join(format!("{label}.png"));
            let frame = StdCommand::new(&ffmpeg)
                .args([
                    "-hide_banner",
                    "-loglevel",
                    "error",
                    "-y",
                    "-ss",
                    seconds,
                    "-i",
                ])
                .arg(&output)
                .args(["-frames:v", "1", "-update", "1"])
                .arg(&frame_path)
                .output()
                .unwrap();
            assert!(
                frame.status.success(),
                "{}",
                String::from_utf8_lossy(&frame.stderr)
            );
        }

        fs::remove_dir_all(&working).unwrap();
        println!("encoder={}", encoder.label);
        println!("video={}", output.display());
        println!("chapters={}", chapters_path.display());
        println!("project={}", project_path.display());
    }
}
