use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    sync::{Arc, LazyLock, Mutex},
    time::UNIX_EPOCH,
};

use anyhow::{Context, Result};
use serde::Deserialize;
use tokio::{process::Command, sync::Semaphore, task::JoinSet};

use crate::{
    models::{MediaInfo, ProbeResult, Rational, SourceFingerprint},
    tools,
};

const MAX_CACHE_ENTRIES: usize = 512;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct CacheKey {
    path: PathBuf,
    size: u64,
    modified_unix_ms: u64,
}

static MEDIA_CACHE: LazyLock<Mutex<HashMap<CacheKey, MediaInfo>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

#[derive(Debug, Deserialize)]
struct ProbeDocument {
    #[serde(default)]
    streams: Vec<ProbeStream>,
    format: Option<ProbeFormat>,
}

#[derive(Debug, Deserialize)]
struct ProbeStream {
    codec_type: Option<String>,
    codec_name: Option<String>,
    width: Option<u32>,
    height: Option<u32>,
    pix_fmt: Option<String>,
    color_space: Option<String>,
    field_order: Option<String>,
    avg_frame_rate: Option<String>,
    r_frame_rate: Option<String>,
    duration: Option<String>,
    nb_frames: Option<String>,
    sample_rate: Option<String>,
    channels: Option<u32>,
    #[serde(default)]
    side_data_list: Vec<ProbeSideData>,
    tags: Option<std::collections::HashMap<String, String>>,
}

#[derive(Debug, Deserialize)]
struct ProbeSideData {
    rotation: Option<f64>,
}

#[derive(Debug, Deserialize)]
struct ProbeFormat {
    duration: Option<String>,
}

fn parse_rational(text: &str) -> Rational {
    let (numerator, denominator) = text.split_once('/').unwrap_or((text, "1"));
    Rational {
        numerator: numerator.parse().unwrap_or(0),
        denominator: denominator.parse().unwrap_or(1),
    }
}

fn fingerprint(path: &Path) -> SourceFingerprint {
    let metadata = fs::metadata(path);
    let size = metadata.as_ref().map(fs::Metadata::len).unwrap_or(0);
    let modified_unix_ms = metadata
        .and_then(|value| value.modified())
        .ok()
        .and_then(|value| value.duration_since(UNIX_EPOCH).ok())
        .map(|value| value.as_millis() as u64)
        .unwrap_or(0);
    SourceFingerprint {
        size,
        modified_unix_ms,
    }
}

fn cache_key(path: &Path, fp: &SourceFingerprint) -> CacheKey {
    let canonical = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    CacheKey {
        path: canonical,
        size: fp.size,
        modified_unix_ms: fp.modified_unix_ms,
    }
}

pub(crate) async fn probe_one(path: &Path) -> Result<MediaInfo> {
    anyhow::ensure!(path.is_file(), "元動画が見つかりません。");
    let fp = fingerprint(path);
    let key = cache_key(path, &fp);
    if let Some(cached) = MEDIA_CACHE.lock().unwrap().get(&key).cloned() {
        return Ok(cached);
    }

    let ffprobe = tools::ffprobe().context("FFprobeが見つかりません。")?;
    let mut command = Command::new(ffprobe);
    tools::hide_console(&mut command);
    let output = command
        .kill_on_drop(true)
        .arg("-v")
        .arg("error")
        .arg("-show_format")
        .arg("-show_streams")
        .arg("-of")
        .arg("json")
        .arg(path)
        .output()
        .await
        .context("FFprobeを起動できませんでした。")?;
    anyhow::ensure!(
        output.status.success(),
        "動画を解析できませんでした: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    let document: ProbeDocument =
        serde_json::from_slice(&output.stdout).context("FFprobeの結果を読み取れませんでした。")?;
    let video = document
        .streams
        .iter()
        .find(|stream| stream.codec_type.as_deref() == Some("video"))
        .context("映像ストリームがありません。")?;
    let audio = document
        .streams
        .iter()
        .find(|stream| stream.codec_type.as_deref() == Some("audio"));

    let fps = [
        video.avg_frame_rate.as_deref(),
        video.r_frame_rate.as_deref(),
    ]
    .into_iter()
    .flatten()
    .map(parse_rational)
    .find(|rate| rate.numerator > 0 && rate.denominator > 0)
    .unwrap_or(Rational {
        numerator: 0,
        denominator: 1,
    });
    let duration_seconds = video
        .duration
        .as_deref()
        .or(document
            .format
            .as_ref()
            .and_then(|format| format.duration.as_deref()))
        .and_then(|value| value.parse::<f64>().ok())
        .unwrap_or(0.0);
    let frame_count = video
        .nb_frames
        .as_deref()
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or_else(|| (duration_seconds * fps.value()).round().max(1.0) as u64);
    let (mut width, mut height) = (video.width.unwrap_or(0), video.height.unwrap_or(0));
    let rotation = video
        .side_data_list
        .iter()
        .find_map(|s| s.rotation)
        .or_else(|| video.tags.as_ref()?.get("rotate")?.parse::<f64>().ok())
        .unwrap_or(0.0);
    if rotation.is_finite() && (rotation.abs() % 180.0 - 90.0).abs() < 0.01 {
        std::mem::swap(&mut width, &mut height);
    }
    let video_codec = video.codec_name.clone().unwrap_or_default();
    let pixel_format = video.pix_fmt.clone().unwrap_or_default();
    let audio_codec = audio.and_then(|stream| stream.codec_name.clone());
    let sample_rate = audio
        .and_then(|stream| stream.sample_rate.as_deref())
        .and_then(|value| value.parse::<u32>().ok());
    let channels = audio.and_then(|stream| stream.channels);
    let mut reasons = Vec::new();
    if video_codec != "h264" {
        reasons.push(format!("映像をH.264へ変換（{video_codec}）"));
    }
    if pixel_format != "yuv420p" {
        reasons.push(format!("色形式をYUV 4:2:0へ変換（{pixel_format}）"));
    }
    if video
        .field_order
        .as_deref()
        .is_some_and(|order| order != "progressive" && order != "unknown")
    {
        reasons.push("映像をプログレッシブへ変換".to_string());
    }
    if audio_codec.as_deref() != Some("aac") {
        reasons.push(format!(
            "音声をAACへ変換（{}）",
            audio_codec.as_deref().unwrap_or("音声なし")
        ));
    }
    if sample_rate != Some(48_000) {
        reasons.push(format!(
            "音声を48kHzへ変換（{}Hz）",
            sample_rate.unwrap_or(0)
        ));
    }
    if channels != Some(2) {
        reasons.push(format!(
            "音声をステレオへ変換（{}ch）",
            channels.unwrap_or(0)
        ));
    }

    let info = MediaInfo {
        duration_seconds,
        width,
        height,
        fps,
        frame_count,
        video_codec,
        pixel_format,
        color_space: video.color_space.clone(),
        audio_codec,
        sample_rate,
        channels,
        has_audio: audio.is_some(),
        needs_conversion: !reasons.is_empty(),
        conversion_reasons: reasons,
        field_order: video.field_order.clone(),
        rotation_degrees: if rotation.is_finite() { rotation } else { 0.0 },
    };

    let mut cache = MEDIA_CACHE.lock().unwrap();
    if cache.len() >= MAX_CACHE_ENTRIES {
        cache.clear();
    }
    cache.insert(key, info.clone());
    Ok(info)
}

pub async fn probe_paths(paths: Vec<String>) -> Vec<ProbeResult> {
    let concurrency = std::thread::available_parallelism()
        .map(|n| n.get().clamp(1, 8))
        .unwrap_or(4);
    let semaphore = Arc::new(Semaphore::new(concurrency));
    let mut join_set = JoinSet::new();

    for (index, raw_path) in paths.into_iter().enumerate() {
        let permit_pool = Arc::clone(&semaphore);
        join_set.spawn(async move {
            let _permit = permit_pool.acquire_owned().await.ok();
            let path = PathBuf::from(&raw_path);
            let file_name = path
                .file_name()
                .map(|value| value.to_string_lossy().into_owned())
                .unwrap_or_else(|| raw_path.clone());
            let source_fingerprint = fingerprint(&path);
            let result = match probe_one(&path).await {
                Ok(media) => ProbeResult {
                    path: raw_path,
                    file_name,
                    fingerprint: source_fingerprint,
                    media: Some(media),
                    error: None,
                },
                Err(error) => ProbeResult {
                    path: raw_path,
                    file_name,
                    fingerprint: source_fingerprint,
                    media: None,
                    error: Some(format!("{error:#}")),
                },
            };
            (index, result)
        });
    }

    let mut ordered = Vec::new();
    while let Some(joined) = join_set.join_next().await {
        if let Ok(item) = joined {
            ordered.push(item);
        }
    }
    ordered.sort_by_key(|(index, _)| *index);
    ordered.into_iter().map(|(_, result)| result).collect()
}

pub const VIDEO_EXTENSIONS: &[&str] = &["mp4", "mkv", "mov", "webm", "mts", "m2ts", "avi", "wmv"];

pub fn video_files(folder: &str) -> Result<Vec<String>> {
    let directory = Path::new(folder);
    anyhow::ensure!(directory.is_dir(), "フォルダーが見つかりません。");
    let mut paths = fs::read_dir(directory)
        .context("フォルダーを読み取れませんでした。")?
        .filter_map(|entry| entry.ok().map(|value| value.path()))
        .filter(|path| {
            path.is_file()
                && path.extension().is_some_and(|extension| {
                    VIDEO_EXTENSIONS.iter().any(|candidate| {
                        extension.to_string_lossy().eq_ignore_ascii_case(candidate)
                    })
                })
        })
        .collect::<Vec<_>>();
    paths.sort_by(|a, b| {
        let order = |path: &Path| {
            path.file_stem()
                .and_then(|stem| stem.to_str())
                .and_then(|stem| stem.split_once('_'))
                .and_then(|(value, _)| value.parse::<u64>().ok())
                .unwrap_or(u64::MAX)
        };
        order(a).cmp(&order(b)).then_with(|| a.cmp(b))
    });
    Ok(paths
        .into_iter()
        .map(|path| path.to_string_lossy().into_owned())
        .collect())
}

#[cfg(test)]
mod tests {
    use std::process::Command as StdCommand;

    use super::{parse_rational, probe_one, probe_paths};
    use crate::tools;

    #[test]
    fn parses_ntsc_frame_rate() {
        let value = parse_rational("60000/1001");
        assert_eq!(value.numerator, 60000);
        assert_eq!(value.denominator, 1001);
        assert!((value.value() - 59.940_059).abs() < 0.001);
    }

    #[test]
    fn lists_mixed_video_formats_in_numeric_order() {
        let temp = tempfile::tempdir().unwrap();
        for name in [
            "10_最後.WMV",
            "2_二番.mkv",
            "1_先頭.MOV",
            "3_三番.webm",
            "4_四番.MTS",
            "5_五番.m2ts",
            "6_六番.avi",
            "7_七番.MP4",
            "8_画像.png",
            "9_偽物.mp4.exe",
        ] {
            std::fs::write(temp.path().join(name), []).unwrap();
        }
        std::fs::create_dir(temp.path().join("0_フォルダー.mp4")).unwrap();
        let paths = super::video_files(temp.path().to_str().unwrap()).unwrap();
        assert_eq!(paths.len(), 8);
        assert!(paths[0].ends_with("1_先頭.MOV"));
        assert!(paths[1].ends_with("2_二番.mkv"));
        assert!(paths[7].ends_with("10_最後.WMV"));
    }

    #[tokio::test]
    async fn rotated_source_reports_the_display_dimensions() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("rotated.mp4");
        let fixture = tools::fixture_path("sample.mp4");
        let output = std::process::Command::new(tools::ffmpeg().unwrap())
            .args(["-v", "error", "-display_rotation:v:0", "90", "-i"])
            .arg(fixture)
            .args(["-c", "copy"])
            .arg(&source)
            .output()
            .unwrap();
        assert!(output.status.success());
        let info = probe_one(&source).await.unwrap();
        assert_eq!((info.width, info.height), (64, 96));
        assert!((info.fps.value() - 30.0).abs() < 0.001);
        assert!((info.rotation_degrees.abs() - 90.0).abs() < 0.1);
    }

    #[tokio::test]
    async fn flags_media_that_requires_conversion() {
        let Some(ffmpeg) = tools::ffmpeg() else {
            return;
        };
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("1_変換テスト.mp4");
        let generated = StdCommand::new(ffmpeg)
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "color=c=green:s=1280x720:r=30:d=0.5",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:sample_rate=44100:duration=0.5",
                "-shortest",
                "-c:v",
                "mpeg4",
                "-q:v",
                "5",
                "-c:a",
                "aac",
                "-ac",
                "1",
            ])
            .arg(&source)
            .status()
            .unwrap();
        assert!(generated.success());

        let media = probe_one(&source).await.unwrap();
        assert!(media.needs_conversion);
        assert!(media
            .conversion_reasons
            .iter()
            .any(|reason| reason.contains("H.264")));
        assert!(media
            .conversion_reasons
            .iter()
            .any(|reason| reason.contains("44100Hz")));
        assert!(media
            .conversion_reasons
            .iter()
            .any(|reason| reason.contains("1ch")));
    }

    #[tokio::test]
    async fn probes_multiple_paths_in_parallel_preserving_input_order() {
        let Some(_) = tools::ffprobe() else {
            return;
        };
        let temp = tempfile::tempdir().unwrap();
        let fixture = tools::fixture_path("sample.mp4");
        let mut paths = Vec::new();
        for index in 0..5 {
            let copy = temp.path().join(format!("{index}_clip.mp4"));
            std::fs::copy(&fixture, &copy).unwrap();
            paths.push(copy.to_string_lossy().into_owned());
        }
        paths.insert(
            2,
            temp.path()
                .join("missing.mp4")
                .to_string_lossy()
                .into_owned(),
        );

        let results = probe_paths(paths.clone()).await;
        assert_eq!(results.len(), paths.len());
        for (index, result) in results.iter().enumerate() {
            assert_eq!(result.path, paths[index]);
            if index == 2 {
                assert!(result.error.is_some());
                assert!(result.media.is_none());
            } else {
                assert!(result.error.is_none());
                assert!(result.media.is_some());
            }
        }
        // Second pass hits the in-memory cache cleanly.
        let cached = probe_paths(paths).await;
        assert_eq!(cached.len(), 6);
        assert!(cached[0].media.is_some());
    }
}
