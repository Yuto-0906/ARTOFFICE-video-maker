use std::path::Path;

use anyhow::{Context, Result};
use aov_core::tools;
use tokio::{io::AsyncReadExt, process::Command};

use crate::frame_buffer::DecodedFrame;

pub fn compute_preview_dimensions(
    src_width: u32,
    src_height: u32,
    max_width: u32,
    max_height: u32,
) -> (u32, u32) {
    let mw = max_width.max(2) & !1;
    let mh = max_height.max(2) & !1;
    if src_width == 0 || src_height == 0 {
        return (mw, mh);
    }
    let scale = (mw as f64 / src_width as f64)
        .min(mh as f64 / src_height as f64)
        .min(1.0);
    let w = (((src_width as f64 * scale).round() as u32) & !1).max(2);
    let h = (((src_height as f64 * scale).round() as u32) & !1).max(2);
    (w, h)
}

pub async fn extract_frame(
    ffmpeg: &Path,
    source: &Path,
    seconds: f64,
    width: u32,
    height: u32,
) -> Result<DecodedFrame> {
    let clamped = seconds.max(0.0);
    let mut command = Command::new(ffmpeg);
    tools::hide_console(&mut command);
    command
        .kill_on_drop(true)
        .args(["-hide_banner", "-loglevel", "error", "-nostdin", "-ss"])
        .arg(format!("{clamped:.6}"))
        .arg("-i")
        .arg(source)
        .args(["-frames:v", "1", "-vf"])
        .arg(format!(
            "scale={width}:{height}:flags=bilinear,setsar=1,format=rgba"
        ))
        .args(["-f", "rawvideo", "-pix_fmt", "rgba", "pipe:1"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());

    let output = command
        .output()
        .await
        .context("プレビューフレームの抽出を起動できませんでした。")?;
    anyhow::ensure!(
        output.status.success(),
        "この位置の映像を表示できませんでした: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    let expected = (width as usize) * (height as usize) * 4;
    anyhow::ensure!(
        output.stdout.len() >= expected,
        "映像フレームを読み取れませんでした。"
    );
    let mut rgba = output.stdout;
    rgba.truncate(expected);
    Ok(DecodedFrame {
        pts_seconds: clamped,
        width,
        height,
        rgba,
    })
}

pub fn spawn_video_stream(
    ffmpeg: &Path,
    source: &Path,
    start_seconds: f64,
    width: u32,
    height: u32,
) -> Result<tokio::process::Child> {
    let mut command = Command::new(ffmpeg);
    tools::hide_console(&mut command);
    command
        .kill_on_drop(true)
        .args(["-hide_banner", "-loglevel", "error", "-nostdin", "-ss"])
        .arg(format!("{:.6}", start_seconds.max(0.0)))
        .arg("-i")
        .arg(source)
        .args(["-map", "0:v:0", "-vf"])
        .arg(format!(
            "scale={width}:{height}:flags=bilinear,setsar=1,format=rgba"
        ))
        .args(["-f", "rawvideo", "-pix_fmt", "rgba", "pipe:1"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null());
    command
        .spawn()
        .context("映像再生ストリームを起動できませんでした。")
}

pub fn spawn_audio_stream(
    ffmpeg: &Path,
    source: &Path,
    start_seconds: f64,
    sample_rate: u32,
) -> Result<tokio::process::Child> {
    let mut command = Command::new(ffmpeg);
    tools::hide_console(&mut command);
    command
        .kill_on_drop(true)
        .args(["-hide_banner", "-loglevel", "error", "-nostdin", "-ss"])
        .arg(format!("{:.6}", start_seconds.max(0.0)))
        .arg("-i")
        .arg(source)
        .args([
            "-map",
            "0:a:0",
            "-vn",
            "-f",
            "f32le",
            "-ar",
            &sample_rate.to_string(),
            "-ac",
            "2",
            "pipe:1",
        ])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null());
    command
        .spawn()
        .context("音声再生ストリームを起動できませんでした。")
}

pub async fn read_exact_or_eof(
    reader: &mut tokio::process::ChildStdout,
    buf: &mut [u8],
) -> Result<bool> {
    let mut offset = 0;
    while offset < buf.len() {
        let n = reader.read(&mut buf[offset..]).await?;
        if n == 0 {
            return Ok(false);
        }
        offset += n;
    }
    Ok(true)
}
