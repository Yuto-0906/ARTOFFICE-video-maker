use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::LazyLock,
};

use regex::Regex;

use crate::models::{ClipV1, CropRectNormalized, ProjectV1, Rational, Resolution};

pub const OUTPUT_FPS: Rational = Rational {
    numerator: 60000,
    denominator: 1001,
};
pub const TRANSITION_SECONDS: f64 = 0.5;
pub const HISTORY_MERGE_MS: u64 = 800;
pub const HISTORY_LIMIT: usize = 200;

pub const VIDEO_EXTENSIONS: &[&str] = &["mp4", "mkv", "mov", "webm", "mts", "m2ts", "avi", "wmv"];
pub const THUMBNAIL_EXTENSIONS: &[&str] = &[
    "jpg", "jpeg", "png", "heic", "heif", "webp", "tif", "tiff", "bmp", "avif", "gif",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedFileName {
    pub order: u32,
    pub band_name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GuessedOrderAndBandName {
    pub order: Option<u32>,
    pub band_name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChapterRow {
    pub seconds: u64,
    pub text: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    Import,
    Trim,
    Thumbnail,
    Export,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Issue {
    pub step: Step,
    pub text: String,
}

fn extension_lower(path: &str) -> String {
    let file_name = path.rsplit(['\\', '/']).next().unwrap_or("");
    let Some((_, ext)) = file_name.rsplit_once('.') else {
        return String::new();
    };
    ext.to_ascii_lowercase()
}

pub fn is_video_path(path: &str) -> bool {
    let ext = extension_lower(path);
    VIDEO_EXTENSIONS.iter().any(|candidate| *candidate == ext)
}

pub fn is_thumbnail_image_path(path: &str) -> bool {
    let ext = extension_lower(path);
    THUMBNAIL_EXTENSIONS
        .iter()
        .any(|candidate| *candidate == ext)
}

pub fn centered_crop_for_aspect(width: u32, height: u32, aspect: f64) -> CropRectNormalized {
    if width == 0 || height == 0 || !aspect.is_finite() || aspect <= 0.0 {
        return CropRectNormalized {
            x: 0.0,
            y: 0.0,
            width: 1.0,
            height: 1.0,
        };
    }
    let source_aspect = width as f64 / height as f64;
    if source_aspect > aspect {
        let crop_width = aspect / source_aspect;
        CropRectNormalized {
            x: (1.0 - crop_width) / 2.0,
            y: 0.0,
            width: crop_width,
            height: 1.0,
        }
    } else {
        let crop_height = source_aspect / aspect;
        CropRectNormalized {
            x: 0.0,
            y: (1.0 - crop_height) / 2.0,
            width: 1.0,
            height: crop_height,
        }
    }
}

pub fn strip_extension(file_name: &str) -> &str {
    match file_name.rsplit_once('.') {
        Some((stem, _)) if !stem.is_empty() => stem,
        _ => file_name,
    }
}

pub fn parse_video_file_name(file_name: &str) -> Option<ParsedFileName> {
    let stem = strip_extension(file_name);
    let separator = stem.find('_')?;
    if separator == 0 || separator == stem.len() - 1 {
        return None;
    }
    let order_text = &stem[..separator];
    let band_name = stem[separator + 1..].trim();
    if band_name.is_empty() || !order_text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let order: u32 = order_text.parse().ok()?;
    if order < 1 {
        return None;
    }
    Some(ParsedFileName {
        order,
        band_name: band_name.to_string(),
    })
}

static LOOSE_ORDER_REGEX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(\d{1,4})[\s_\-.．、・]+(.+)$").unwrap());

/// 「01 バンド名」「1-バンド名」など，アンダースコア以外の区切りも受け付ける。
/// 番号が無い場合はファイル名をそのままバンド名にする。
pub fn guess_order_and_band_name(file_name: &str) -> GuessedOrderAndBandName {
    if let Some(strict) = parse_video_file_name(file_name) {
        return GuessedOrderAndBandName {
            order: Some(strict.order),
            band_name: strict.band_name,
        };
    }
    let stem = strip_extension(file_name).trim();
    if let Some(captures) = LOOSE_ORDER_REGEX.captures(stem) {
        if let (Some(order_match), Some(band_match)) = (captures.get(1), captures.get(2)) {
            if let Ok(order) = order_match.as_str().parse::<u32>() {
                let band_name = band_match.as_str().trim();
                if order >= 1 && !band_name.is_empty() {
                    return GuessedOrderAndBandName {
                        order: Some(order),
                        band_name: band_name.to_string(),
                    };
                }
            }
        }
    }
    GuessedOrderAndBandName {
        order: None,
        band_name: stem.to_string(),
    }
}

pub fn sort_clips_by_order(clips: &[ClipV1]) -> Vec<ClipV1> {
    let mut sorted = clips.to_vec();
    sorted.sort_by(|a, b| {
        a.order
            .cmp(&b.order)
            .then_with(|| a.band_name.cmp(&b.band_name))
    });
    sorted
}

pub fn duplicate_orders(clips: &[ClipV1]) -> HashSet<u32> {
    let mut counts: HashMap<u32, usize> = HashMap::new();
    for (index, clip) in clips.iter().enumerate() {
        if index > 0 && clip.join_with_previous {
            continue;
        }
        *counts.entry(clip.order).or_insert(0) += 1;
    }
    counts
        .into_iter()
        .filter_map(|(order, count)| (count > 1).then_some(order))
        .collect()
}

pub fn clip_groups(clips: &[ClipV1]) -> Vec<Vec<ClipV1>> {
    let mut groups: Vec<Vec<ClipV1>> = Vec::new();
    for (index, clip) in clips.iter().enumerate() {
        if index == 0 || !clip.join_with_previous {
            groups.push(vec![clip.clone()]);
        } else if let Some(last) = groups.last_mut() {
            last.push(clip.clone());
        }
    }
    groups
}

pub fn band_count(clips: &[ClipV1]) -> usize {
    clip_groups(clips).len()
}

pub fn renumber_clip_orders(clips: &[ClipV1]) -> Vec<ClipV1> {
    let mut order = 0_u32;
    clips
        .iter()
        .enumerate()
        .map(|(index, clip)| {
            let join_with_previous = index > 0 && clip.join_with_previous;
            if !join_with_previous {
                order += 1;
            }
            let mut updated = clip.clone();
            updated.order = order;
            updated.join_with_previous = join_with_previous;
            updated
        })
        .collect()
}

pub fn move_clip_group(clips: &[ClipV1], source_id: &str, target_id: &str) -> Vec<ClipV1> {
    let mut groups = clip_groups(clips);
    let Some(source_index) = groups
        .iter()
        .position(|group| group.iter().any(|clip| clip.id == source_id))
    else {
        return clips.to_vec();
    };
    let Some(target_index) = groups
        .iter()
        .position(|group| group.iter().any(|clip| clip.id == target_id))
    else {
        return clips.to_vec();
    };
    if source_index == target_index {
        return clips.to_vec();
    }
    let moving = groups.remove(source_index);
    groups.insert(target_index, moving);
    let flattened: Vec<ClipV1> = groups.into_iter().flatten().collect();
    renumber_clip_orders(&flattened)
}

pub fn frame_to_seconds(frame: u64, fps: Rational) -> f64 {
    let value = fps.value();
    if value > 0.0 {
        frame as f64 / value
    } else {
        0.0
    }
}

pub fn seconds_to_frame(seconds: f64, fps: Rational) -> u64 {
    if !seconds.is_finite() || seconds <= 0.0 {
        return 0;
    }
    (seconds * fps.value()).round().max(0.0) as u64
}

pub fn clip_duration_seconds(clip: &ClipV1) -> f64 {
    let frames = clip.out_frame_exclusive.saturating_sub(clip.in_frame);
    frame_to_seconds(frames, clip.media.fps).max(0.0)
}

pub fn project_duration_seconds(clips: &[ClipV1]) -> f64 {
    if clips.is_empty() {
        return 0.0;
    }
    let total: f64 = clips.iter().map(clip_duration_seconds).sum();
    let transitions = clips
        .iter()
        .skip(1)
        .filter(|clip| !clip.join_with_previous)
        .count();
    (total - TRANSITION_SECONDS * transitions as f64).max(0.0)
}

pub fn chapter_rows(clips: &[ClipV1]) -> Vec<ChapterRow> {
    let mut cursor = 0.0_f64;
    let mut rows = Vec::new();
    for (index, clip) in clips.iter().enumerate() {
        if index == 0 || !clip.join_with_previous {
            rows.push(ChapterRow {
                seconds: cursor.floor().max(0.0) as u64,
                text: clip.band_name.clone(),
            });
        }
        cursor += clip_duration_seconds(clip);
        if index + 1 < clips.len() && !clips[index + 1].join_with_previous {
            cursor -= TRANSITION_SECONDS;
        }
    }
    rows
}

pub fn format_chapter_time(total_seconds: f64) -> String {
    let value = if total_seconds.is_finite() {
        total_seconds.floor().max(0.0) as u64
    } else {
        0
    };
    let hours = value / 3600;
    let minutes = (value % 3600) / 60;
    let seconds = value % 60;
    format!("{hours}:{minutes:02}:{seconds:02}")
}

pub fn format_clock(total_seconds: f64) -> String {
    if !total_seconds.is_finite() {
        return "0:00:00.000".to_string();
    }
    let value = total_seconds.max(0.0);
    let floored = value.floor();
    let whole = floored as u64;
    let hours = whole / 3600;
    let minutes = (whole % 3600) / 60;
    let seconds = whole % 60;
    let milliseconds = ((value - floored) * 1000.0).floor().clamp(0.0, 999.0) as u64;
    format!("{hours}:{minutes:02}:{seconds:02}.{milliseconds:03}")
}

static CLOCK_REGEX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(\d+):([0-5]?\d):([0-5]?\d)(?:\.(\d{1,3}))?$").unwrap());

pub fn parse_clock(value: &str) -> Option<f64> {
    let captures = CLOCK_REGEX.captures(value.trim())?;
    let hours: u64 = captures.get(1)?.as_str().parse().ok()?;
    let minutes: u64 = captures.get(2)?.as_str().parse().ok()?;
    let seconds: u64 = captures.get(3)?.as_str().parse().ok()?;
    let milliseconds: u64 = match captures.get(4) {
        Some(m) => {
            let text = m.as_str();
            let padded = format!("{text:0<3}");
            padded.parse().ok()?
        }
        None => 0,
    };
    Some((hours * 3600 + minutes * 60 + seconds) as f64 + milliseconds as f64 / 1000.0)
}

pub fn estimate_output_bytes(
    duration_seconds: f64,
    resolution: Resolution,
    source: Option<(u32, u32)>,
) -> f64 {
    let video_mbps = match resolution {
        Resolution::Source => {
            let (width, height) = source.unwrap_or((1920, 1080));
            let raw = 15.0 * (width as f64) * (height as f64) / (1920.0 * 1080.0);
            raw.clamp(4.0, 80.0)
        }
        Resolution::P1080 => 15.0,
        Resolution::P1440 => 30.0,
    };
    let total_mbps = video_mbps + 0.384;
    (duration_seconds * total_mbps * 1_000_000.0) / 8.0
}

pub fn format_bytes(bytes: f64) -> String {
    if bytes < 1024.0 {
        return format!("{bytes:.0} B");
    }
    const UNITS: &[&str] = &["KB", "MB", "GB", "TB"];
    let mut value = bytes / 1024.0;
    let mut index = 0;
    while value >= 1024.0 && index < UNITS.len() - 1 {
        value /= 1024.0;
        index += 1;
    }
    let decimals = if value >= 10.0 { 1 } else { 2 };
    format!("{value:.decimals$} {}", UNITS[index])
}

pub fn chapter_warnings(clips: &[ClipV1]) -> Vec<String> {
    let mut warnings = Vec::new();
    let groups = clip_groups(clips);
    if !groups.is_empty() && groups.len() < 3 {
        warnings.push("YouTubeのチャプターは3つ以上ないと表示されません。".to_string());
    }
    for group in groups {
        let duration: f64 = group.iter().map(clip_duration_seconds).sum();
        if duration < 10.0 {
            warnings.push(format!(
                "{}：10秒未満のため，YouTubeではチャプターになりません。",
                group[0].band_name
            ));
        }
    }
    warnings
}

pub fn basename(path: &str) -> &str {
    path.rsplit(['\\', '/']).next().unwrap_or(path)
}

pub fn parent_directory(path: &str) -> &str {
    let index = path.rfind(['/', '\\']);
    match index {
        Some(pos) if pos > 0 => &path[..pos],
        _ => "",
    }
}

pub fn parent_folder_name(path: &str) -> String {
    let pieces: Vec<&str> = path
        .split(['\\', '/'])
        .filter(|segment| !segment.is_empty())
        .collect();
    if pieces.len() >= 2 {
        pieces[pieces.len() - 2].to_string()
    } else {
        "ライブ動画".to_string()
    }
}

/// 時間軸の目盛り間隔（秒）。幅に対しておおよそ max_ticks 本以内に収める。
pub fn ruler_step(duration_seconds: f64, max_ticks: usize) -> u64 {
    const STEPS: &[u64] = &[1, 2, 5, 10, 15, 30, 60, 120, 300, 600, 900, 1800, 3600];
    STEPS
        .iter()
        .copied()
        .find(|&step| duration_seconds / (step as f64) <= max_ticks as f64)
        .unwrap_or(7200)
}

/// 書き出しを止める読込エラーか。旧版で付けたファイル名の注意は対象外。
pub fn is_blocking_import_error(import_error: Option<&str>) -> bool {
    import_error.is_some_and(|message| !message.is_empty() && !message.starts_with("ファイル名"))
}

pub fn safe_event_name(value: &str) -> String {
    let mut cleaned: String = value
        .trim()
        .chars()
        .map(|ch| {
            if matches!(ch, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*')
                || (ch as u32) <= 0x1F
            {
                '_'
            } else {
                ch
            }
        })
        .collect();
    while cleaned.ends_with(['.', ' ']) {
        cleaned.pop();
    }
    if cleaned.is_empty() {
        "ライブ動画".to_string()
    } else {
        cleaned
    }
}

pub fn project_issues(project: &ProjectV1, output_directory: &str) -> Vec<Issue> {
    let mut issues = Vec::new();
    if project.clips.is_empty() {
        issues.push(Issue {
            step: Step::Import,
            text: "動画が追加されていません".to_string(),
        });
    }
    let groups = clip_groups(&project.clips);
    for clip in &project.clips {
        let band = groups
            .iter()
            .find(|group| group.iter().any(|candidate| candidate.id == clip.id))
            .map(|group| group[0].band_name.as_str())
            .filter(|name| !name.is_empty())
            .unwrap_or(&clip.source_file_name);
        if is_blocking_import_error(clip.import_error.as_deref()) {
            issues.push(Issue {
                step: Step::Import,
                text: format!(
                    "{band}：{}",
                    clip.import_error.as_deref().unwrap_or_default()
                ),
            });
        } else if !clip.media.has_audio {
            issues.push(Issue {
                step: Step::Import,
                text: format!("{band}：音声が入っていない動画は使えません"),
            });
        }
    }
    for group in &groups {
        if group[0].band_name.trim().is_empty() {
            issues.push(Issue {
                step: Step::Import,
                text: format!("{}：バンド名が空です", group[0].source_file_name),
            });
        }
    }
    if project.event_name.trim().is_empty() {
        issues.push(Issue {
            step: Step::Export,
            text: "ファイル名（イベント名）が空です".to_string(),
        });
    }
    if output_directory.trim().is_empty() {
        issues.push(Issue {
            step: Step::Export,
            text: "保存先が決まっていません".to_string(),
        });
    }
    issues
}

/// Undo/Redo 履歴管理（同一キーは 800ms 以内の連続変更を 1 単位にまとめる）
#[derive(Debug, Clone)]
pub struct History<T> {
    past: VecDeque<T>,
    future: Vec<T>,
    last_key: Option<String>,
    last_at_ms: u64,
}

impl<T> Default for History<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T> History<T> {
    pub fn new() -> Self {
        Self {
            past: VecDeque::new(),
            future: Vec::new(),
            last_key: None,
            last_at_ms: 0,
        }
    }

    pub fn clear(&mut self) {
        self.past.clear();
        self.future.clear();
        self.last_key = None;
        self.last_at_ms = 0;
    }

    pub fn can_undo(&self) -> bool {
        !self.past.is_empty()
    }

    pub fn can_redo(&self) -> bool {
        !self.future.is_empty()
    }

    pub fn past_len(&self) -> usize {
        self.past.len()
    }

    pub fn future_len(&self) -> usize {
        self.future.len()
    }

    pub fn record(&mut self, previous_snapshot: T, key: Option<&str>, now_ms: u64) {
        let should_merge = match (key, self.last_key.as_deref()) {
            (Some(k), Some(last)) => {
                k == last && now_ms.saturating_sub(self.last_at_ms) < HISTORY_MERGE_MS
            }
            _ => false,
        };
        if !should_merge {
            self.past.push_back(previous_snapshot);
            if self.past.len() > HISTORY_LIMIT {
                self.past.pop_front();
            }
        }
        self.last_key = key.map(str::to_string);
        self.last_at_ms = now_ms;
        self.future.clear();
    }

    pub fn undo(&mut self, current: T) -> Option<T> {
        let previous = self.past.pop_back()?;
        self.future.push(current);
        self.last_key = None;
        Some(previous)
    }

    pub fn redo(&mut self, current: T) -> Option<T> {
        let next = self.future.pop()?;
        self.past.push_back(current);
        self.last_key = None;
        Some(next)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{FrameRate, MediaInfo, SourceFingerprint};

    fn sample_clip(name: &str, seconds: f64) -> ClipV1 {
        let fps = Rational {
            numerator: 60000,
            denominator: 1001,
        };
        let frame_count = (seconds * fps.value()).round() as u64;
        ClipV1 {
            id: name.to_string(),
            source_path: format!(r"C:\動画\1_{name}.MP4"),
            source_file_name: format!("1_{name}.MP4"),
            fingerprint: SourceFingerprint {
                size: 1,
                modified_unix_ms: 1,
            },
            order: 1,
            band_name: name.to_string(),
            in_frame: 0,
            out_frame_exclusive: frame_count,
            media: MediaInfo {
                duration_seconds: seconds,
                width: 1920,
                height: 1080,
                fps,
                frame_count,
                video_codec: "h264".to_string(),
                pixel_format: "yuv420p".to_string(),
                color_space: Some("bt709".to_string()),
                audio_codec: Some("aac".to_string()),
                sample_rate: Some(48000),
                channels: Some(2),
                has_audio: true,
                needs_conversion: false,
                conversion_reasons: Vec::new(),
                field_order: None,
                rotation_degrees: 0.0,
            },
            join_with_previous: false,
            import_error: None,
        }
    }

    #[test]
    fn checks_supported_video_and_thumbnail_extensions_case_insensitively() {
        assert!(is_video_path(r"C:\動画\1_バンド.MP4"));
        assert!(is_video_path(r"C:\動画\1_バンド.mp4"));
        for ext in ["mkv", "MOV", "webm", "MTS", "m2ts", "AVI", "wmv"] {
            assert!(is_video_path(&format!("C:/動画/1_バンド.{ext}")));
        }
        for ext in ["mp3", "txt", "mp4.exe", ""] {
            assert!(!is_video_path(&format!("C:/動画/1_バンド.{ext}")));
        }
        for ext in [
            "jpg", "JPEG", "png", "HEIC", "heif", "webp", "TIF", "tiff", "BMP", "avif", "GIF",
        ] {
            assert!(is_thumbnail_image_path(&format!(
                "C:\\写真\\集合写真.{ext}"
            )));
        }
        assert!(!is_thumbnail_image_path(r"C:\写真\集合写真.svg"));
    }

    #[test]
    fn normalizes_centered_16_9_crop() {
        let crop = centered_crop_for_aspect(2731, 1536, 16.0 / 9.0);
        assert_eq!(crop.height, 1.0);
        let expected_w = (16.0 / 9.0) / (2731.0 / 1536.0);
        assert!((crop.width - expected_w).abs() < 1e-10);
        assert!((crop.x - (1.0 - crop.width) / 2.0).abs() < 1e-10);
        assert_eq!(crop.y, 0.0);

        let vertical = centered_crop_for_aspect(3000, 4000, 16.0 / 9.0);
        assert_eq!(vertical.x, 0.0);
        assert!((vertical.y - 0.2890625).abs() < 1e-10);
        assert_eq!(vertical.width, 1.0);
        assert!((vertical.height - 0.421875).abs() < 1e-10);
    }

    #[test]
    fn parses_video_file_names_and_sorts_numerically() {
        assert_eq!(
            parse_video_file_name("12_Mrs._GREEN_APPLE.MP4"),
            Some(ParsedFileName {
                order: 12,
                band_name: "Mrs._GREEN_APPLE".to_string()
            })
        );
        assert_eq!(
            parse_video_file_name("2_東京 事変_コピー.MP4"),
            Some(ParsedFileName {
                order: 2,
                band_name: "東京 事変_コピー".to_string()
            })
        );
        assert_eq!(parse_video_file_name("MOSHIMO.MP4"), None);
        assert_eq!(parse_video_file_name("A_MOSHIMO.MP4"), None);
        assert_eq!(parse_video_file_name("0_MOSHIMO.MP4"), None);
        assert_eq!(parse_video_file_name("1_.MP4"), None);

        let mut clips = vec![
            sample_clip("十番", 10.0),
            sample_clip("二番", 10.0),
            sample_clip("一番", 10.0),
        ];
        clips[0].order = 10;
        clips[1].order = 2;
        clips[2].order = 1;
        let orders: Vec<u32> = sort_clips_by_order(&clips)
            .into_iter()
            .map(|c| c.order)
            .collect();
        assert_eq!(orders, vec![1, 2, 10]);

        let mut dups = vec![
            sample_clip("a", 1.0),
            sample_clip("b", 1.0),
            sample_clip("c", 1.0),
            sample_clip("d", 1.0),
            sample_clip("e", 1.0),
        ];
        for (c, o) in dups.iter_mut().zip([1, 2, 2, 10, 10]) {
            c.order = o;
        }
        let found = duplicate_orders(&dups);
        assert!(found.contains(&2) && found.contains(&10) && found.len() == 2);

        let mut joined = vec![
            sample_clip("a", 1.0),
            sample_clip("a2", 1.0),
            sample_clip("b", 1.0),
        ];
        joined[0].order = 1;
        joined[1].order = 1;
        joined[1].join_with_previous = true;
        joined[2].order = 2;
        assert!(duplicate_orders(&joined).is_empty());
    }

    #[test]
    fn calculates_chapters_and_warnings() {
        let clips = vec![
            sample_clip("A", 20.8),
            sample_clip("B", 30.2),
            sample_clip("C", 10.0),
        ];
        assert_eq!(
            chapter_rows(&clips),
            vec![
                ChapterRow {
                    seconds: 0,
                    text: "A".to_string()
                },
                ChapterRow {
                    seconds: 20,
                    text: "B".to_string()
                },
                ChapterRow {
                    seconds: 50,
                    text: "C".to_string()
                },
            ]
        );
        assert!((project_duration_seconds(&clips) - 60.0).abs() < 0.1);
        assert_eq!(format_chapter_time(0.0), "0:00:00");
        assert_eq!(format_chapter_time(7325.9), "2:02:05");
        assert_eq!(
            chapter_warnings(&[sample_clip("A", 8.0), sample_clip("B", 12.0)]),
            vec![
                "YouTubeのチャプターは3つ以上ないと表示されません。",
                "A：10秒未満のため，YouTubeではチャプターになりません。",
            ]
        );

        let first = sample_clip("分割バンド", 10.0);
        let mut cont = sample_clip("分割バンド", 8.0);
        cont.id = "分割バンド-part2".to_string();
        cont.join_with_previous = true;
        let next = sample_clip("次のバンド", 20.0);
        let combined = vec![first, cont, next];
        assert_eq!(band_count(&combined), 2);
        assert_eq!(
            clip_groups(&combined)
                .into_iter()
                .map(|g| g.len())
                .collect::<Vec<_>>(),
            vec![2, 1]
        );
        assert_eq!(
            chapter_rows(&combined),
            vec![
                ChapterRow {
                    seconds: 0,
                    text: "分割バンド".to_string()
                },
                ChapterRow {
                    seconds: 17,
                    text: "次のバンド".to_string()
                },
            ]
        );
        assert!((project_duration_seconds(&combined) - 37.5).abs() < 0.1);
        assert_eq!(
            chapter_warnings(&combined),
            vec!["YouTubeのチャプターは3つ以上ないと表示されません。"]
        );
    }

    #[test]
    fn reorders_clip_groups_without_splitting_parts() {
        let first = sample_clip("A", 10.0);
        let mut cont = sample_clip("A", 8.0);
        cont.id = "A-part2".to_string();
        cont.join_with_previous = true;
        let mut second = sample_clip("B", 10.0);
        second.id = "B".to_string();
        let mut third = sample_clip("C", 10.0);
        third.id = "C".to_string();

        let moved = move_clip_group(&[first, cont, second, third], "A", "C");
        let ids: Vec<&str> = moved.iter().map(|c| c.id.as_str()).collect();
        let orders: Vec<u32> = moved.iter().map(|c| c.order).collect();
        let joins: Vec<bool> = moved.iter().map(|c| c.join_with_previous).collect();
        assert_eq!(ids, vec!["B", "C", "A", "A-part2"]);
        assert_eq!(orders, vec![1, 2, 3, 3]);
        assert_eq!(joins, vec![false, false, false, true]);

        let mut bad_first = sample_clip("A", 10.0);
        bad_first.join_with_previous = true;
        assert!(!renumber_clip_orders(&[bad_first])[0].join_with_previous);
    }

    #[test]
    fn parses_time_and_estimates_size_and_guesses_names() {
        assert_eq!(parse_clock("1:02:03.250"), Some(3723.25));
        assert_eq!(parse_clock("1:99:00"), None);
        let fps = Rational {
            numerator: 60000,
            denominator: 1001,
        };
        assert!((frame_to_seconds(600, fps) - 10.01).abs() < 1e-6);
        assert_eq!(seconds_to_frame(10.01, fps), 600);

        let p = ProjectV1 {
            schema_version: 1,
            app_version: "0.4.0".to_string(),
            event_name: "Live".to_string(),
            clips: Vec::new(),
            output_resolution: Resolution::Source,
            output_frame_rate: FrameRate::Source,
            transition_ms: 500,
            thumbnail: None,
            output_directory: None,
        };
        assert!(p.validate().is_ok());

        assert_eq!(
            estimate_output_bytes(60.0, Resolution::Source, Some((3840, 2160))),
            (60_000_000.0 + 384_000.0) * 60.0 / 8.0
        );
        assert_eq!(
            estimate_output_bytes(60.0, Resolution::P1080, None),
            (15_000_000.0 + 384_000.0) * 60.0 / 8.0
        );

        assert_eq!(
            guess_order_and_band_name("01 MOSHIMO.mp4"),
            GuessedOrderAndBandName {
                order: Some(1),
                band_name: "MOSHIMO".to_string()
            }
        );
        assert_eq!(
            guess_order_and_band_name("3-東京事変.MOV"),
            GuessedOrderAndBandName {
                order: Some(3),
                band_name: "東京事変".to_string()
            }
        );
        assert_eq!(
            guess_order_and_band_name("2_Mrs. GREEN APPLE.MP4"),
            GuessedOrderAndBandName {
                order: Some(2),
                band_name: "Mrs. GREEN APPLE".to_string()
            }
        );
        assert_eq!(
            guess_order_and_band_name("MOSHIMO.mp4"),
            GuessedOrderAndBandName {
                order: None,
                band_name: "MOSHIMO".to_string()
            }
        );
        assert_eq!(
            guess_order_and_band_name("0_MOSHIMO.mp4"),
            GuessedOrderAndBandName {
                order: None,
                band_name: "0_MOSHIMO".to_string()
            }
        );
    }

    #[test]
    fn formats_paths_rulers_errors_and_history_merge() {
        assert_eq!(parent_directory(r"C:\ライブ\1_A.mp4"), r"C:\ライブ");
        assert_eq!(parent_directory("/Users/a/live/1_A.mp4"), "/Users/a/live");
        assert_eq!(ruler_step(40.0, 8), 5);
        assert_eq!(ruler_step(1800.0, 8), 300);
        assert!(!is_blocking_import_error(Some(
            "ファイル名を「出演順_バンド名.拡張子」にしてください。"
        )));
        assert!(is_blocking_import_error(Some("元動画が見つかりません。")));
        assert!(!is_blocking_import_error(None));

        let mut history = History::new();
        history.record("v0".to_string(), Some("trim:1:in"), 1000);
        history.record("v1".to_string(), Some("trim:1:in"), 1400);
        assert_eq!(history.past_len(), 1);
        history.record("v2".to_string(), Some("trim:1:in"), 2500);
        assert_eq!(history.past_len(), 2);
        assert_eq!(history.undo("v3".to_string()), Some("v2".to_string()));
        assert_eq!(history.redo("v2".to_string()), Some("v3".to_string()));
    }
}
